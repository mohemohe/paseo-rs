//! Archive and restore share a checkout gate. The registry also excludes new
//! references during removal. Filesystem work runs off the async runtime.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::archive::{Teardown, TeardownTarget, run_teardown};
use super::worktree::{RefSnapshot, repository_default_base_ref};
use crate::services::git::{
    CheckoutObservation,
    snapshot::{archive_ahead, branch_name_from_ref},
};
use paseo_core::agent_storage::AgentStorage;
use paseo_core::bounded_command::run_bounded_capturing_output;
use paseo_core::managed_workspace;
use paseo_core::paths::normalize_path_for_identity;
use paseo_core::registry::{RegistryRecord, WorkspaceKind, WorkspaceRecord, WorkspaceRegistry};
use paseo_core::workspace_provisioning::{
    self as provisioning, GitClient, SystemProcessRunner, read_paseo_worktree_metadata_in_git_dir,
    validate_new_worktree_path, write_paseo_worktree_metadata,
};
use paseo_protocol::ArchiveWorkspaceDirectoryLeftBehind;

const UNPROVEN: &str = "Could not verify the archived worktree identity.";

fn kept_commit_ref(commit: &str) -> String {
    format!("refs/paseo/kept-commits/{commit}")
}

pub(super) fn git(cwd: &Path, args: &[&str]) -> io::Result<String> {
    run_git(Command::new("git"), cwd, args)
}

fn run_git(mut command: Command, cwd: &Path, args: &[&str]) -> io::Result<String> {
    command
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    let output = run_bounded_capturing_output(&mut command, None, Duration::from_secs(120))?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

/// Upstream readWorktreeHeadReference preserves detached commits as well as branch names.
pub(super) fn head(workspace: &WorkspaceRecord) -> Option<String> {
    let root = Path::new(workspace.worktree_root.as_deref().unwrap_or(&workspace.cwd));
    if workspace.kind != WorkspaceKind::Worktree || !root.join(".git").exists() {
        return None;
    }
    git(root, &["symbolic-ref", "--quiet", "HEAD"])
        .or_else(|_| git(root, &["rev-parse", "--verify", "HEAD^{commit}"]))
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

// Match upstream ensureLocalBranch: try a fresh origin fetch before using a
// unique remote-tracking ref, which can also be available offline.
fn recover_remote_branch(repo: &Path, refs: &RefSnapshot, branch: &str) -> io::Result<bool> {
    git(repo, &["check-ref-format", "--branch", branch])?;
    let local = format!("refs/heads/{branch}");
    if refs.remotes.iter().any(|remote| remote == "origin")
        && git(repo, &["fetch", "origin", &format!("{local}:{local}")]).is_ok()
    {
        return Ok(true);
    }
    let mut candidates = refs
        .remotes
        .iter()
        .map(|remote| format!("refs/remotes/{remote}/{branch}"))
        .filter(|reference| refs.refs.contains(reference));
    let Some(remote) = candidates.next() else {
        return Ok(false);
    };
    if candidates.next().is_some() {
        return Ok(false);
    }
    git(repo, &["branch", "--track", branch, &remote])?;
    Ok(true)
}

fn legacy_root(home: &Path, cwd: &str) -> Option<String> {
    let configured = crate::services::worktrees_root(home);
    Path::new(cwd)
        .ancestors()
        .filter_map(Path::to_str)
        .take_while(|path| {
            provisioning::is_paseo_owned_worktree_path(path, home, configured.as_deref())
        })
        .last()
        .map(str::to_owned)
}

pub(super) fn checkout_identity(record: &WorkspaceRecord) -> String {
    normalize_path_for_identity(record.worktree_root.as_deref().unwrap_or(&record.cwd))
}

fn manager_restore(
    home: &Path,
    repo: &Path,
    workspace: &WorkspaceRecord,
    refs: &RefSnapshot,
    registry: &WorkspaceRegistry,
) -> io::Result<bool> {
    use serde_json::json;
    let (Some(id), Some(path)) = (
        workspace.worktree_manager_plugin_id.as_deref(),
        workspace.worktree_root.as_deref(),
    ) else {
        return Ok(false);
    };
    let Some(restore) = crate::services::plugin::worktree_plugins(home)
        .and_then(|plugins| plugins.worktree_restorer(id))
    else {
        return Ok(false);
    };
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let Ok(snapshot) = provisioning::snapshot_worktree_restore(&client, repo) else {
        return Ok(false);
    };
    let expected = crate::services::plugin::validate_worktree_path(Path::new(path), repo, false)
        .map_err(io::Error::other)?;
    let saved = workspace.base_branch.as_deref();
    let mut base = saved.and_then(|b| provisioning::resolve_plugin_base_ref(&client, repo, b).ok());
    let mut generated = None;
    let branch = super::recovery::branch(workspace);
    let target = if let Some(branch) = branch {
        if base.is_none() {
            base = workspace.base_branch.clone();
        }
        json!({"type":"branch", "branch":branch})
    } else {
        if base.is_none() {
            base = repository_default_base_ref(refs, repo)?;
        }
        let reference = base
            .as_deref()
            .ok_or_else(|| io::Error::other("Missing worktree base"))?;
        client.refresh_remote_base_ref(repo, reference)?;
        if let Some(commit) = &workspace.head {
            json!({"type":"commit", "commit":commit})
        } else {
            generated = Some(format!(
                "restored/{:.8}",
                uuid::Uuid::new_v4().simple().to_string()
            ));
            json!({"type":"from-base", "branch":generated, "baseRef":reference})
        }
    };
    let identity = checkout_identity(workspace);
    let untrusted = workspace.untrusted_source.is_some()
        || registry
            .list_all()?
            .iter()
            .any(|r| r.untrusted_source.is_some() && checkout_identity(r) == identity);
    let Some(returned) = restore(
        json!({"repoRoot":repo,"path":path,"target":target,"baseRef":base,"untrusted":untrusted}),
    )
    .map_err(io::Error::other)?
    else {
        return Ok(false);
    };
    let root = crate::services::plugin::validate_worktree_path(Path::new(&returned), repo, true)
        .map_err(io::Error::other)?;
    snapshot.verify_root(&client, repo, &root, id)?;
    // Only a newly registered checkout of this repository may be removed.
    let validate = || {
        if root != expected {
            return Err(io::Error::other(format!(
                "Plugin {id} restored worktree to {}, expected {path}",
                root.display()
            )));
        }
        let expected_head = branch
            .or(generated.as_deref())
            .map(|b| format!("refs/heads/{b}"))
            .or_else(|| workspace.head.clone());
        if head(workspace) != expected_head {
            return Err(io::Error::other(format!(
                "Plugin {id} restored the wrong HEAD, expected {expected_head:?}"
            )));
        }
        if generated.is_some()
            && let Some(reference) = &base
            && git(&root, &["rev-parse", "HEAD"])?
                != git(
                    repo,
                    &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                )?
        {
            return Err(io::Error::other("Restored branch does not match base"));
        }
        let cwd = Path::new(&workspace.cwd);
        if !cwd.is_dir() || !cwd.canonicalize()?.starts_with(&root) {
            return Err(io::Error::other(
                "Selected project directory is missing from the restored worktree",
            ));
        }
        let name = base
            .as_deref()
            .map(branch_name_from_ref)
            .unwrap_or_else(|| branch.unwrap_or("restored").to_owned());
        provisioning::write_worktree_metadata(
            &root,
            &name,
            base.as_deref(),
            None,
            Some(id),
            workspace.untrusted_source.as_ref(),
        )?;
        provisioning::seed_paseo_config_file(repo, &root)
    };
    if let Err(error) = validate() {
        let actual = git(&root, &["branch", "--show-current"]).ok();
        if let Err(failure) = super::worktree::rollback_checkout(
            home,
            repo,
            &root,
            Some(id),
            actual.as_deref().map(str::trim).filter(|b| !b.is_empty()),
            untrusted,
        ) {
            return Err(io::Error::other(format!(
                "{error} (rollback failed: {failure})"
            )));
        }
        return Err(error);
    }
    Ok(true)
}

pub(super) fn recover(
    paseo_home: &Path,
    registry: &WorkspaceRegistry,
    workspace: &WorkspaceRecord,
    project_root: &str,
    allow_missing_branch_fallback: bool,
) -> io::Result<Option<WorkspaceRecord>> {
    if Path::new(&workspace.cwd).is_dir() {
        return Ok(None);
    }
    let repo = Path::new(workspace.main_repo_root.as_deref().unwrap_or(project_root));
    let mut target = workspace.clone();
    let refs = RefSnapshot::read(repo)?;
    let _ = git(repo, &["worktree", "prune"]);
    if target.kind == WorkspaceKind::Worktree {
        if target.worktree_root.is_none() {
            target.worktree_root = legacy_root(paseo_home, &target.cwd);
        }
        target.head = target.head.filter(|h| !h.is_empty());
        target.branch = target.branch.filter(|b| !b.is_empty());
        if manager_restore(paseo_home, repo, &target, &refs, registry)? {
            target.head = head(&target);
            return Ok(Some(target));
        }
    }
    target.worktree_manager_plugin_id = None;
    if let Some(branch) = super::recovery::branch(&target)
        && !refs.refs.contains(&format!("refs/heads/{branch}"))
        && !recover_remote_branch(repo, &refs, branch)?
        && allow_missing_branch_fallback
    {
        // A symbolic HEAD does not also store a commit.
        target.head = None;
        target.branch = None;
    }
    if target.head.is_none()
        && target.branch.is_none()
        && let Some(base) = &target.base_branch
        && git(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )
        .is_err()
    {
        target.base_branch = None;
    }
    restore_checkout(paseo_home, &target, project_root, true)?;
    target.head = head(&target);
    Ok(Some(target))
}

/// Recreate the original checkout before publishing any unarchived record.
/// A branch may have advanced. A detached checkout must use its exact commit.
pub(super) fn restore(
    paseo_home: &Path,
    workspace: &WorkspaceRecord,
    project_root: &str,
) -> io::Result<()> {
    restore_checkout(paseo_home, workspace, project_root, false)
}

fn restore_checkout(
    paseo_home: &Path,
    workspace: &WorkspaceRecord,
    project_root: &str,
    recovery: bool,
) -> io::Result<()> {
    let cwd = Path::new(&workspace.cwd);
    if workspace.kind != WorkspaceKind::Worktree {
        return if cwd.is_dir() {
            Ok(())
        } else {
            Err(io::Error::other(
                "The archived workspace directory no longer exists and cannot be recreated.",
            ))
        };
    }
    let repo_path = workspace.main_repo_root.as_deref().unwrap_or(project_root);
    let repo = Path::new(repo_path);
    let path = workspace.worktree_root.as_deref().unwrap_or(&workspace.cwd);
    let root = Path::new(path);
    if root.try_exists()? {
        // A manual worktree can reuse both the path and the branch. Check
        // the source registration and, for Paseo checkouts, its own marker.
        let (registered, _) = verified_root(paseo_home, workspace, repo, root)?;
        let expected = workspace.head.clone().or_else(|| {
            workspace
                .branch
                .as_ref()
                .map(|branch| format!("refs/heads/{branch}"))
        });
        if !cwd.is_dir()
            || !cwd.canonicalize()?.starts_with(registered)
            || expected.is_none()
            || head(workspace) != expected
        {
            return Err(io::Error::other(
                "The checkout does not match the archived worktree.",
            ));
        }
        return Ok(());
    }
    if !recovery && !workspace.is_paseo_owned_worktree {
        return Err(io::Error::other("Cannot recreate an external worktree."));
    }
    validate_new_worktree_path(root, repo_path)?;
    if root.is_symlink()
        || !Path::new(&normalize_path_for_identity(&workspace.cwd))
            .starts_with(normalize_path_for_identity(path))
    {
        return Err(io::Error::other("Invalid archived worktree path"));
    }

    let base = match &workspace.base_branch {
        Some(base) => Some(base.clone()),
        None => repository_default_base_ref(&RefSnapshot::read(repo)?, repo)?,
    };
    let branch = super::recovery::branch(workspace);
    if let Some(branch) = branch {
        git(repo, &["check-ref-format", "--branch", branch])?;
        git(
            repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )?;
        git(repo, &["worktree", "add", "--", path, branch])?;
    } else if let Some(commit) = &workspace.head {
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::other("Invalid archived worktree commit"));
        }
        // Older archives have only the SHA. Never follow a moved pin.
        let kept = kept_commit_ref(commit);
        let target = if git(repo, &["show-ref", "--verify", "--hash", &kept])
            .is_ok_and(|sha| sha.trim() == commit)
        {
            &kept
        } else {
            commit
        };
        git(repo, &["worktree", "add", "--detach", "--", path, target])?;
    } else {
        let base = base
            .as_deref()
            .ok_or_else(|| io::Error::other("Missing worktree base"))?;
        let name = format!("restored/{:.8}", uuid::Uuid::new_v4().simple().to_string());
        git(repo, &["worktree", "add", "-b", &name, "--", path, base])?;
    }
    let validate = || {
        if workspace.head.is_some() && head(workspace) != workspace.head {
            return Err(io::Error::other(
                "The restored worktree HEAD changed during undo.",
            ));
        }
        if !cwd.is_dir() || !cwd.canonicalize()?.starts_with(root.canonicalize()?) {
            return Err(io::Error::other(
                "Selected project directory is missing from the restored worktree",
            ));
        }
        let name = base
            .as_deref()
            .map(branch_name_from_ref)
            .unwrap_or_else(|| branch.unwrap_or("restored").to_owned());
        if !workspace.is_paseo_owned_worktree {
            return Ok(());
        }
        write_paseo_worktree_metadata(root, &name, base.as_deref())?;
        if let Some(source) = &workspace.untrusted_source {
            super::setup::set_untrusted_source(root, Some(source))?;
        }
        Ok(())
    };
    if let Err(error) = validate() {
        // Only roll back a clean checkout this invocation created.
        let _ = git(repo, &["worktree", "remove", path]);
        return Err(error);
    }
    Ok(())
}

/// A linked checkout has a separate admin directory under the *source* repository's
/// common dir. Neither a stale registry path nor a copied marker suffices on its own.
fn verified_root(
    paseo_home: &Path,
    workspace: &WorkspaceRecord,
    repo: &Path,
    root: &Path,
) -> io::Result<(PathBuf, Option<serde_json::Value>)> {
    if !root.is_absolute() || root.is_symlink() || !root.join(".git").symlink_metadata()?.is_file()
    {
        return Err(io::Error::other(UNPROVEN));
    }
    let root = root.canonicalize()?;
    let path = root.to_str().ok_or_else(|| io::Error::other(UNPROVEN))?;
    if !Path::new(&normalize_path_for_identity(&workspace.cwd)).starts_with(&root)
        || repo.canonicalize()?.starts_with(&root)
        || paseo_home.canonicalize()?.starts_with(&root)
    {
        return Err(io::Error::other(UNPROVEN));
    }
    let common = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let admin = git(&root, &["rev-parse", "--absolute-git-dir"])?;
    let admin = fs::canonicalize(admin.trim_end())?;
    // Check both directions. A stale .git file can point at a different live
    // worktree's admin dir (and therefore at that worktree's marker).
    let checkout_link = fs::read_to_string(admin.join("gitdir"))?;
    let registrations = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let mismatch = "The Git registration or Paseo metadata does not match the archived worktree.";
    if admin.parent() != Some(&fs::canonicalize(common.trim_end())?.join("worktrees"))
        || admin.join(checkout_link.trim_end()).canonicalize()? != root.join(".git")
        || !registrations
            .split('\0')
            .any(|entry| entry.strip_prefix("worktree ") == Some(path))
    {
        return Err(io::Error::other(mismatch));
    }
    // External worktrees may be reopened without a marker, but are never
    // eligible for removal. An owned worktree always requires its marker.
    let metadata = read_paseo_worktree_metadata_in_git_dir(&admin);
    if workspace.is_paseo_owned_worktree && metadata.is_none() {
        return Err(io::Error::other(mismatch));
    }
    Ok((root, metadata))
}

pub(super) struct ArchiveCheckout {
    pub(super) head: String,
    commit: String,
    ahead: u64,
    pub(super) teardown: Vec<TeardownTarget>,
}

impl ArchiveCheckout {
    fn same_revision(&self, other: &Self) -> bool {
        self.head == other.head && self.commit == other.commit && self.ahead == other.ahead
    }
}

fn inspect(root: &Path, workspace: &WorkspaceRecord) -> io::Result<ArchiveCheckout> {
    let head = head(workspace).ok_or_else(|| io::Error::other("Missing worktree HEAD"))?;
    let commit = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?
        .trim()
        .to_owned();
    let ahead = match head.strip_prefix("refs/heads/") {
        Some(branch) => archive_ahead(root, branch)
            .ok_or_else(|| io::Error::other("Git could not check the upstream branch."))?,
        None => 0,
    };
    Ok(ArchiveCheckout {
        head,
        commit,
        ahead,
        teardown: Vec::new(),
    })
}

fn assert_clean(root: &Path) -> io::Result<()> {
    // Match upstream assertCleanWorktree, including Git's exclusion of ignored files.
    let status = git(
        root,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .map_err(|_| io::Error::other("Git could not check the worktree for uncommitted changes."))?;
    if !status.is_empty() {
        return Err(io::Error::other("The worktree has uncommitted changes."));
    }
    Ok(())
}

/// The checkout that archiving this workspace deletes. None when it is not a proven Paseo
/// worktree, or a workspace outside `removing` still uses it.
pub(super) fn disposable_root(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    workspace: &WorkspaceRecord,
    removing: &[String],
) -> io::Result<Option<PathBuf>> {
    if workspace.kind != WorkspaceKind::Worktree || !workspace.is_paseo_owned_worktree {
        return Ok(None);
    }
    let (Some(path), Some(repo)) = (&workspace.worktree_root, &workspace.main_repo_root) else {
        return Ok(None);
    };
    let Ok((root, _)) = verified_root(paseo_home, workspace, Path::new(repo), Path::new(path))
    else {
        return Ok(None);
    };
    let used = workspaces.list_active()?.iter().any(|record| {
        record.workspace_id != workspace.workspace_id
            && !removing.contains(&record.workspace_id)
            && record.references_checkout(&root)
    });
    Ok((!used).then_some(root))
}

/// Only a proven, last-reference checkout can be removed. Validate it before
/// stopping agents, then check again at the point of removal.
pub(super) fn preflight(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    workspace: &WorkspaceRecord,
    check_clean_early: bool,
    observed: Option<&CheckoutObservation>,
) -> io::Result<Option<ArchiveCheckout>> {
    let Some(root) = disposable_root(paseo_home, workspaces, workspace, &[])? else {
        return Ok(None);
    };
    let checkout = inspect(&root, workspace)?;
    // Preserve single-workspace preflight when there is no teardown to run.
    // Defer config errors to removal so the archived checkout is retained.
    if check_clean_early
        && let Ok(config) = paseo_core::paseo_config::load_paseo_config(Path::new(&workspace.cwd))
        && config.is_none_or(|config| config.worktree.teardown.is_empty())
    {
        assert_clean(&root)?;
    }
    // The 0.20.3 wire has no separate confirmation bit for unpushed commits.
    // An ahead-only confirmation sends force=false. Reject a changed warning.
    if checkout.ahead > 0
        && observed.is_some_and(|seen| {
            checkout.ahead > seen.ahead || seen.head.as_ref() != Some(&checkout.commit)
        })
    {
        return Err(io::Error::other(
            "The worktree has new unpushed commits. Check its status again.",
        ));
    }
    Ok(Some(checkout))
}

/// A nested checkout can belong to a different repository, so the outer
/// repository's worktree list alone cannot prove the directory is safe.
pub(super) fn assert_no_nested_linked_worktrees(root: &Path) -> io::Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        for entry in entries {
            let entry = entry?;
            let is_directory = entry.file_type()?.is_dir();
            if entry.file_name() != ".git" {
                if is_directory {
                    pending.push(entry.path());
                }
                continue;
            }
            // Submodules and clones with a separate Git directory can also
            // have a .git file, but their admin dir has no commondir file.
            if directory != root && !is_directory {
                let common = git(
                    &directory,
                    &[
                        "rev-parse",
                        "--path-format=absolute",
                        "--git-path",
                        "commondir",
                    ],
                )?;
                if Path::new(common.trim_end()).try_exists()? {
                    return Err(io::Error::other(format!(
                        "Refusing to delete worktree {}: contains nested Git worktree {}",
                        root.display(),
                        directory.display(),
                    )));
                }
            }
        }
    }
    Ok(())
}

/// A manager may decline, but a failed or incomplete removal must not trigger
/// a second, Git-based deletion. Shared by archive and creation rollback.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_manager_remove(
    paseo_home: &Path,
    plugin_id: &str,
    repo: &Path,
    root: &Path,
    branch: Option<&str>,
    reason: &str,
    force: bool,
    untrusted: bool,
) -> io::Result<bool> {
    let Some(plugins) = crate::services::plugin::worktree_plugins(paseo_home) else {
        return Ok(false);
    };
    let request = serde_json::json!({
        "repoRoot": repo,
        "path": root,
        "branch": branch,
        "reason": reason,
        "force": force,
        "untrusted": untrusted,
    });
    if !plugins
        .try_worktree_managers_remove(plugin_id, request)
        .map_err(io::Error::other)?
    {
        return Ok(false);
    }
    if root.try_exists()? {
        return Err(io::Error::other(format!(
            "Plugin {plugin_id} worktree.remove reported removed, but the directory still exists: {}",
            root.display(),
        )));
    }
    let _ = git(repo, &["worktree", "prune"]);
    Ok(true)
}

fn remove(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    agents: &AgentStorage,
    workspace: &WorkspaceRecord,
    force: bool,
    expected: Option<&ArchiveCheckout>,
    canceled: &AtomicBool,
) -> io::Result<Option<bool>> {
    let (Some(path), Some(repo)) = (&workspace.worktree_root, &workspace.main_repo_root) else {
        return Err(io::Error::other(UNPROVEN));
    };
    let repo = Path::new(repo);
    let (root, metadata) = verified_root(paseo_home, workspace, repo, Path::new(path))?;
    let Some(_reservation) = workspaces.reserve_checkout_removal(&root)? else {
        return Ok(Some(false));
    };
    // A sibling may have persisted archivedAt and crashed before its own
    // agent teardown. It still needs the checkout until that archive resumes.
    let active_ids: HashSet<_> = agents
        .list_active()?
        .into_iter()
        .filter_map(|agent| agent.workspace_id)
        .collect();
    let records = workspaces.list_all()?;
    if records.iter().any(|record| {
        active_ids.contains(&record.workspace_id) && record.references_checkout(&root)
    }) {
        return Err(io::Error::other("The checkout still has active agents."));
    }
    let checkout = inspect(&root, workspace)?;
    let Some(expected) = expected.filter(|saved| saved.same_revision(&checkout)) else {
        return Err(io::Error::other("The worktree changed during archive."));
    };
    if workspace.head.as_ref() != Some(&checkout.head) {
        return Err(io::Error::other("The worktree changed during archive."));
    }
    assert_no_nested_linked_worktrees(&root)?;
    if canceled.load(Ordering::Acquire) {
        return Ok(None);
    }
    // The final archive can include teardown targets from sibling workspaces.
    let blocked = workspace.untrusted_source.is_some()
        || metadata
            .as_ref()
            .is_some_and(|m| !m["untrustedSource"].is_null())
        || records.iter().any(|record| {
            record.untrusted_source.is_some()
                && Path::new(&normalize_path_for_identity(
                    record.worktree_root.as_deref().unwrap_or(&record.cwd),
                )) == root
        });
    let teardown = if blocked {
        Teardown::Skipped
    } else {
        run_teardown(paseo_home, &root, repo, workspace, &expected.teardown)?
    };
    match teardown {
        Teardown::Failed => return Ok(Some(false)),
        Teardown::Completed => {
            // Lifecycle scripts can modify the checkout or create a nested worktree.
            if !checkout.same_revision(&inspect(&root, workspace)?) {
                return Err(io::Error::other("The worktree changed during archive."));
            }
            assert_no_nested_linked_worktrees(&root)?;
        }
        Teardown::Skipped => {}
    }
    if !force {
        assert_clean(&root)?;
    }
    // Status and traversal can take time. Recheck the registration and its
    // marker even if a replacement has the same HEAD and branch.
    let (verified, metadata) = verified_root(paseo_home, workspace, repo, Path::new(path))?;
    if verified != root {
        return Err(io::Error::other(UNPROVEN));
    }
    if canceled.load(Ordering::Acquire) {
        return Ok(None);
    }
    // A saved SHA alone is not a GC root once the linked HEAD disappears.
    git(
        repo,
        &[
            "update-ref",
            "--no-deref",
            &kept_commit_ref(&checkout.commit),
            &checkout.commit,
        ],
    )?;
    if canceled.load(Ordering::Acquire) {
        return Ok(None);
    }
    // A directory workspace archived last may never have recorded the manager.
    let manager = workspace.worktree_manager_plugin_id.as_deref().or_else(|| {
        metadata.as_ref()?["worktreeManagerPluginId"]
            .as_str()
            .filter(|id| !id.is_empty())
    });
    if let Some(plugin_id) = manager
        && try_manager_remove(
            paseo_home,
            plugin_id,
            repo,
            &root,
            checkout.head.strip_prefix("refs/heads/"),
            "archive",
            force,
            blocked,
        )?
    {
        return Ok(Some(true));
    }
    if force {
        remove_forced(repo, &root)?;
    } else {
        remove_clean(repo, &root)?;
    }
    Ok(Some(true))
}

/// Upstream deletePaseoWorktree with force: Git can unregister the checkout and still leave
/// files behind, for example while a build writes to it, so finish the deletion here.
fn remove_forced(repo: &Path, root: &Path) -> io::Result<()> {
    let path = root.to_str().ok_or_else(|| io::Error::other(UNPROVEN))?;
    let _ = git(repo, &["worktree", "remove", "--force", path]);
    remove_with_retries(root, |root| fs::remove_dir_all(root))?;
    let _ = git(repo, &["worktree", "prune"]);
    Ok(())
}

/// Upstream removeCleanWorktree: never deletes files that Git did not check.
fn remove_clean(repo: &Path, root: &Path) -> io::Result<()> {
    let path = root.to_str().ok_or_else(|| io::Error::other(UNPROVEN))?;
    // The refusal below is matched by its text.
    let mut command = Command::new("git");
    command.env("LC_ALL", "C");
    let Err(error) = run_git(command, repo, &["worktree", "remove", path]) else {
        return Ok(());
    };
    if error
        .to_string()
        .ends_with("fatal: working trees containing submodules cannot be moved or removed")
    {
        // Git refuses even a clean initialized submodule. Recheck the contents before
        // using Git's submodule removal path, without a recursive fallback.
        assert_no_nested_linked_worktrees(root)?;
        assert_clean(root)?;
        return git(repo, &["worktree", "remove", "--force", path]).map(|_| ());
    }
    // Git can unregister the checkout even when removal fails. Only finish removing an
    // empty directory so files left behind stay recoverable.
    let unregistered =
        git(repo, &["worktree", "list", "--porcelain", "-z"]).is_ok_and(|registrations| {
            !registrations
                .split('\0')
                .any(|entry| entry.strip_prefix("worktree ") == Some(path))
        });
    if unregistered && remove_with_retries(root, |root| fs::remove_dir(root)).is_ok() {
        return Ok(());
    }
    Err(error)
}

fn remove_with_retries(root: &Path, remove: fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let mut result = Ok(());
    for delay in [0, 100, 300, 700, 1500] {
        std::thread::sleep(Duration::from_millis(delay));
        result = match remove(root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
        if result.is_ok() {
            if !root.try_exists()? {
                break;
            }
            result = Err(io::Error::other(format!(
                "Directory still present after removal: {}",
                root.display(),
            )));
        }
    }
    result
}

/// The directory archiving a workspace without a project deletes. None when Paseo does not own
/// it, or a workspace outside `removing` still uses it.
pub(super) fn managed_root<'a>(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    workspace: &'a WorkspaceRecord,
    removing: &[String],
) -> io::Result<Option<&'a Path>> {
    let Some(root) = managed_workspace::owned_root(paseo_home, &workspace.cwd)
        .filter(|_| workspace.is_paseo_owned_directory)
    else {
        return Ok(None);
    };
    let identity = normalize_path_for_identity(&workspace.cwd);
    let used = workspaces.list_active()?.iter().any(|record| {
        record.workspace_id != workspace.workspace_id
            && !removing.contains(&record.workspace_id)
            && record.references_checkout(Path::new(&identity))
    });
    Ok((!used).then_some(root))
}

/// Upstream `recreateManagedWorkspaceRoot`.
pub(super) fn recreate_managed(paseo_home: &Path, workspace: &WorkspaceRecord) -> io::Result<()> {
    let root = managed_workspace::owned_root(paseo_home, &workspace.cwd).ok_or_else(|| {
        io::Error::other(format!(
            "Not a Paseo managed workspace directory: {}",
            workspace.cwd
        ))
    })?;
    fs::create_dir_all(root)
}

/// Upstream `ManagedDirectoryBacking.dispose`. Without `force` only an empty directory goes.
fn remove_managed(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    workspace: &WorkspaceRecord,
    force: bool,
) -> Option<(bool, Option<ArchiveWorkspaceDirectoryLeftBehind>)> {
    let removed = (|| {
        let root = managed_workspace::owned_root(paseo_home, &workspace.cwd)
            .ok_or_else(|| io::Error::other("Not a Paseo managed workspace directory."))?;
        let Some(_reservation) = workspaces
            .reserve_checkout_removal(Path::new(&normalize_path_for_identity(&workspace.cwd)))?
        else {
            return Ok(false);
        };
        let removal = if force {
            remove_with_retries(root, |root| fs::remove_dir_all(root))
        } else {
            fs::remove_dir(root)
        };
        match removal {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                Err(io::Error::other("The workspace folder is not empty."))
            }
            result => result.map(|()| true),
        }
    })();
    Some(match removed {
        Ok(removed) => (removed, None),
        Err(error) => (
            false,
            Some(ArchiveWorkspaceDirectoryLeftBehind {
                path: workspace.cwd.clone(),
                reason: error.to_string(),
            }),
        ),
    })
}

/// None denotes cancellation before the point of no return. A failed cleanup
/// still leaves the workspace archived, with a reason for the retained checkout.
pub(super) fn remove_if_unreferenced(
    paseo_home: &Path,
    workspaces: &WorkspaceRegistry,
    agents: &AgentStorage,
    workspace: &WorkspaceRecord,
    force: bool,
    expected: Option<&ArchiveCheckout>,
    canceled: &AtomicBool,
) -> Option<(bool, Option<ArchiveWorkspaceDirectoryLeftBehind>)> {
    if canceled.load(Ordering::Acquire) {
        return None;
    }
    if workspace.is_paseo_owned_directory {
        return remove_managed(paseo_home, workspaces, workspace, force);
    }
    if workspace.kind != WorkspaceKind::Worktree || !workspace.is_paseo_owned_worktree {
        return Some((false, None));
    }
    match remove(
        paseo_home, workspaces, agents, workspace, force, expected, canceled,
    ) {
        Ok(result) => result.map(|removed| (removed, None)),
        Err(error) => Some((
            false,
            Some(ArchiveWorkspaceDirectoryLeftBehind {
                path: workspace
                    .worktree_root
                    .clone()
                    .unwrap_or_else(|| workspace.cwd.clone()),
                reason: error.to_string(),
            }),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::registry::create_workspace_record;
    use paseo_core::workspace_provisioning::write_paseo_worktree_metadata;

    #[test]
    fn forced_removal_requires_real_ownership_and_last_reference() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let path = home.path().join("custom-location");
        let cwd = path.to_string_lossy().into_owned();
        git(repo.path(), &["init", "-b", "main"])?;
        git(
            repo.path(),
            &[
                "-c",
                "user.name=Paseo",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        )?;
        git(repo.path(), &["worktree", "add", "-b", "topic", &cwd])?;
        let mut workspace = create_workspace_record(
            "project".to_owned(),
            cwd.clone(),
            WorkspaceKind::Worktree,
            "topic".into(),
            "2026-01-01T00:00:00Z".into(),
        );
        workspace.is_paseo_owned_worktree = true;
        workspace.worktree_root = Some(cwd.clone());
        workspace.main_repo_root = Some(repo.path().to_string_lossy().into_owned());
        assert_eq!(head(&workspace).as_deref(), Some("refs/heads/topic"));
        let records = WorkspaceRegistry::new(home.path().join("workspaces.json"));
        let agents = AgentStorage::new(home.path().join("agents"));
        let canceled = AtomicBool::new(false);
        workspace.head = head(&workspace);
        let attempt = || {
            let expected = preflight(home.path(), &records, &workspace, false, None).unwrap();
            remove_if_unreferenced(
                home.path(),
                &records,
                &agents,
                &workspace,
                true,
                expected.as_ref(),
                &canceled,
            )
        };
        fs::write(path.join("dirty"), "keep me")?;
        assert!(matches!(attempt(), Some((false, Some(_)))));
        assert!(
            path.join("dirty").is_file(),
            "the registry flag alone is insufficient"
        );

        write_paseo_worktree_metadata(&path, "main", Some("refs/heads/main"))?;
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias)?;
        let mut sibling = workspace.clone();
        sibling.workspace_id = "sibling".into();
        sibling.cwd = alias.to_string_lossy().into_owned();
        sibling.worktree_root = None;
        records.upsert(sibling.clone())?;
        assert_eq!(attempt(), Some((false, None)));
        records.archive(&sibling.workspace_id, "2026-01-02T00:00:00Z")?;
        canceled.store(true, Ordering::Release);
        assert_eq!(attempt(), None);
        assert!(path.join("dirty").is_file());
        canceled.store(false, Ordering::Release);
        assert_eq!(attempt(), Some((true, None)));
        assert!(!path.exists());
        Ok(())
    }
}
