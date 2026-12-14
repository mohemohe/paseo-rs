//! Checkout mutations behind the workspace header's split button: commit,
//! pull and push of the current branch.
//!
//! Ported from upstream v0.20.3 `utils/checkout-git.ts` (`commitChanges`,
//! `pullCurrentBranch`, `abortGitPullConflictState`, `pushCurrentBranch`,
//! `refreshCurrentBranchTrackedRefAfterPush`). Every function here blocks and
//! must run on the blocking pool.

use std::path::Path;
use std::time::Duration;

use paseo_protocol::{CheckoutError, CheckoutErrorCode};

use super::snapshot::{
    GitCli, PushTarget, current_branch, parse_branch_merge_head_ref, resolve_push_target,
    stored_branch_name,
};
use crate::services::process::run_bounded;

/// Upstream runs every mutation with a 120 s timeout.
const GIT_MUTATION_TIMEOUT: Duration = Duration::from_secs(120);
/// A daemon has no terminal: credential prompts must fail instead of hanging.
const NON_INTERACTIVE_GIT_ENV: [(&str, &str); 3] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "0"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];
/// Upstream `COMMIT_MESSAGE_FALLBACK`: the message upstream's generator falls
/// back to when no agent can write one. This daemon does not run an agent for
/// commit messages, so a commit without a message uses it directly.
pub(crate) const COMMIT_MESSAGE_FALLBACK: &str = "Update files";

fn unknown(message: impl Into<String>) -> CheckoutError {
    CheckoutError {
        code: CheckoutErrorCode::Unknown,
        message: message.into(),
    }
}

/// Upstream `NotGitRepoError`.
fn not_git_repo(cwd: &str) -> CheckoutError {
    CheckoutError {
        code: CheckoutErrorCode::NotGitRepo,
        message: format!("Not a git repository: {cwd}"),
    }
}

/// Upstream `runGitCommand` for a write: an error carries upstream's message.
fn run_git(cwd: &Path, args: &[&str]) -> Result<String, CheckoutError> {
    let command = format!("git {}", args.join(" "));
    let output = run_bounded(
        Path::new("git"),
        args,
        cwd,
        &NON_INTERACTIVE_GIT_ENV,
        None,
        GIT_MUTATION_TIMEOUT,
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::TimedOut => unknown(format!(
            "Git command timed out after {}ms: {command}",
            GIT_MUTATION_TIMEOUT.as_millis()
        )),
        _ => unknown(format!("Git command failed: {command} ({error})")),
    })?;
    if output.success {
        return Ok(output.stdout);
    }
    let stderr = output.stderr.trim();
    Err(unknown(format!(
        "Git command failed: {command} (exit code: {}, signal: none)\n{}",
        output
            .code
            .map_or_else(|| "null".to_owned(), |code| code.to_string()),
        if stderr.is_empty() {
            "(no stderr)"
        } else {
            stderr
        }
    )))
}

fn require_git_repo(cwd: &str) -> Result<GitCli, CheckoutError> {
    let git = GitCli::new(Path::new(cwd));
    if git.stdout(&["rev-parse", "--git-dir"]).is_none() {
        return Err(not_git_repo(cwd));
    }
    Ok(git)
}

/// Upstream `commitChanges` (`addAll` defaults to true).
pub(crate) fn commit_changes(
    cwd: &str,
    message: Option<&str>,
    add_all: bool,
) -> Result<(), CheckoutError> {
    let message = message
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .unwrap_or(COMMIT_MESSAGE_FALLBACK);
    let git = require_git_repo(cwd)?;
    if add_all {
        run_git(git.cwd(), &["add", "-A"])?;
    }
    run_git(git.cwd(), &["commit", "-m", message])?;
    Ok(())
}

/// Upstream `pullCurrentBranch`.
pub(crate) fn pull_current_branch(cwd: &str) -> Result<(), CheckoutError> {
    let git = require_git_repo(cwd)?;
    if current_branch(&git).is_none() {
        return Err(unknown("Unable to determine current branch for pull"));
    }
    if let Err(error) = run_git(git.cwd(), &["pull"]) {
        abort_pull_conflict_state(&git);
        return Err(error);
    }
    Ok(())
}

/// Upstream `abortGitPullConflictState`.
fn abort_pull_conflict_state(git: &GitCli) {
    let Some(git_dir) = git.stdout(&["rev-parse", "--absolute-git-dir"]) else {
        return;
    };
    let git_dir = Path::new(git_dir.trim());
    if git_dir.join("MERGE_HEAD").exists() {
        let _ = run_git(git.cwd(), &["merge", "--abort"]);
    }
    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        let _ = run_git(git.cwd(), &["rebase", "--abort"]);
    }
}

/// Upstream `pushCurrentBranch`: the destination is resolved again right
/// before anything is sent.
pub(crate) fn push_current_branch(cwd: &str, paseo_home: &Path) -> Result<(), CheckoutError> {
    let git = require_git_repo(cwd)?;
    let Some(branch) = current_branch(&git) else {
        return Err(unknown("Unable to determine current branch for push"));
    };
    let paseo_owned = git
        .stdout(&["rev-parse", "--show-toplevel"])
        .is_some_and(|root| {
            paseo_core::workspace_provisioning::is_paseo_owned_worktree_path(
                root.trim(),
                paseo_home,
                None,
            )
        });
    // Branch settings are read under the stored name; the refspec keeps git's
    // disambiguated spelling (upstream `readStoredBranchName`).
    let stored = stored_branch_name(&git, &branch);
    match resolve_push_target(&git, &stored, paseo_owned) {
        PushTarget::Refused(reason) => Err(unknown(reason)),
        PushTarget::Configured { remote, head_ref } => {
            run_git(
                git.cwd(),
                &["push", &remote, &format!("HEAD:refs/heads/{head_ref}")],
            )?;
            refresh_tracked_ref_after_push(&git, &stored, &remote, &head_ref);
            Ok(())
        }
        PushTarget::Upstream { remote, head_ref } => {
            run_git(
                git.cwd(),
                &[
                    "push",
                    "-u",
                    &remote,
                    &format!("HEAD:refs/heads/{head_ref}"),
                ],
            )?;
            Ok(())
        }
        PushTarget::Publish => {
            run_git(
                git.cwd(),
                &["push", "-u", super::snapshot::PUBLISH_REMOTE, &branch],
            )?;
            Ok(())
        }
    }
}

/// Upstream `refreshCurrentBranchTrackedRefAfterPush`.
fn refresh_tracked_ref_after_push(git: &GitCli, branch: &str, remote: &str, head_ref: &str) {
    let tracking_remote = git.config(&format!("branch.{branch}.remote"));
    let tracking_merge = git.config(&format!("branch.{branch}.merge"));
    let tracking_head = tracking_merge
        .as_deref()
        .and_then(parse_branch_merge_head_ref);
    if tracking_remote.is_none() && tracking_merge.is_none() {
        if !update_remote_tracking_ref(git, remote, head_ref) {
            return;
        }
        let _ = run_git(
            git.cwd(),
            &["config", &format!("branch.{branch}.remote"), remote],
        );
        let _ = run_git(
            git.cwd(),
            &[
                "config",
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{head_ref}"),
            ],
        );
        return;
    }
    let (Some(tracking_remote), Some(tracking_head)) = (tracking_remote, tracking_head) else {
        return;
    };
    if tracking_head != head_ref {
        return;
    }
    let push_url = |name: &str| {
        git.config(&format!("remote.{name}.pushurl"))
            .or_else(|| git.config(&format!("remote.{name}.url")))
    };
    let tracking_url = push_url(&tracking_remote);
    if tracking_url.is_none() || tracking_url != push_url(remote) {
        return;
    }
    update_remote_tracking_ref(git, &tracking_remote, &tracking_head);
}

/// Upstream `updateRemoteTrackingRef`.
fn update_remote_tracking_ref(git: &GitCli, remote: &str, head_ref: &str) -> bool {
    let tracking_ref = format!("refs/remotes/{remote}/{head_ref}");
    if !git
        .run(&["check-ref-format", &tracking_ref])
        .is_some_and(|output| output.success)
    {
        return false;
    }
    run_git(git.cwd(), &["update-ref", &tracking_ref, "HEAD"]).is_ok()
}
