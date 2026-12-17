//! Blocking checkout, stash and merge operations from upstream checkout-git.ts.

use std::path::Path;

use paseo_protocol::{
    CheckoutError, CheckoutErrorCode, CheckoutMergeFromBaseRequestPayload,
    CheckoutMergeRequestPayload, CheckoutMergeStrategy, CheckoutSwitchBranchSource,
    RequiredNullable, StashEntry,
};

use super::mutation::{run_git, unknown};
use super::snapshot::{GitCli, GitFacts, branch_name_from_ref, current_branch, stored_branch_name};
use crate::services::workspace::worktree::RefSnapshot;

fn validate_branch(git: &GitCli, branch: &str) -> Result<(), CheckoutError> {
    // --branch expands previous-checkout shorthand. Accept only literal names.
    if git
        .stdout(&["check-ref-format", "--branch", branch])
        .as_deref()
        != Some(branch)
    {
        return Err(unknown(format!("Invalid branch: {branch}")));
    }
    Ok(())
}

fn refs(cwd: &Path) -> Result<RefSnapshot, CheckoutError> {
    RefSnapshot::read(cwd).map_err(|error| unknown(error.to_string()))
}

fn remote_branch(refs: &RefSnapshot, branch: &str) -> Option<String> {
    let mut candidates = refs
        .remotes
        .iter()
        .map(|remote| format!("refs/remotes/{remote}/{branch}"))
        .filter(|reference| refs.refs.contains(reference));
    let origin = format!("refs/remotes/origin/{branch}");
    if refs.refs.contains(&origin) {
        return Some(origin);
    }
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn dirty(cwd: &Path) -> Result<bool, CheckoutError> {
    Ok(
        !run_git(cwd, &["status", "--porcelain", "--untracked-files=normal"])?
            .trim()
            .is_empty(),
    )
}

pub(super) fn switch_branch(
    cwd: &str,
    branch: &str,
) -> Result<CheckoutSwitchBranchSource, CheckoutError> {
    let trimmed = branch.trim();
    let name = trimmed
        .strip_prefix("refs/heads/")
        .or_else(|| trimmed.strip_prefix("refs/remotes/"))
        .unwrap_or(trimmed);
    let name = name.strip_prefix("origin/").unwrap_or(name);
    if matches!(name, "" | "HEAD" | "origin") {
        return Err(unknown(format!("Branch not found: {branch}")));
    }
    checkout(&GitCli::new(Path::new(cwd)), name, true)
}

fn checkout(
    git: &GitCli,
    branch: &str,
    require_clean: bool,
) -> Result<CheckoutSwitchBranchSource, CheckoutError> {
    validate_branch(git, branch)?;
    let refs = refs(git.cwd())?;
    let local = format!("refs/heads/{branch}");
    let remote = if refs.refs.contains(&local) {
        None
    } else {
        Some(
            remote_branch(&refs, branch)
                .ok_or_else(|| unknown(format!("Branch not found: {branch}")))?,
        )
    };
    if require_clean && dirty(git.cwd())? {
        return Err(unknown(
            "Working directory has uncommitted changes. Commit or stash before switching branches.",
        ));
    }
    if let Some(remote) = remote {
        run_git(git.cwd(), &["checkout", "-b", branch, "--track", &remote])?;
        return Ok(CheckoutSwitchBranchSource::Remote);
    }
    if git.stdout(&["symbolic-ref", "--quiet", "HEAD"]) != Some(local) {
        run_git(git.cwd(), &["checkout", branch, "--"])?;
    }
    Ok(CheckoutSwitchBranchSource::Local)
}

const STASH_PREFIX: &str = "paseo-auto-stash:";

pub(super) fn stash_save(cwd: &str, branch: Option<&str>) -> Result<(), CheckoutError> {
    let label = branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed");
    run_git(
        Path::new(cwd),
        &[
            "stash",
            "push",
            "--include-untracked",
            "-m",
            &format!("{STASH_PREFIX} {label}"),
        ],
    )?;
    Ok(())
}

pub(super) fn stash_pop(cwd: &str, index: u32) -> Result<(), CheckoutError> {
    run_git(
        Path::new(cwd),
        &["stash", "pop", &format!("stash@{{{index}}}")],
    )?;
    Ok(())
}

pub(super) fn stash_list(cwd: &str, paseo_only: bool) -> Result<Vec<StashEntry>, CheckoutError> {
    let listing = run_git(Path::new(cwd), &["stash", "list", "--format=%gd%x00%s"])?;
    Ok(listing
        .lines()
        .filter_map(|line| {
            let (selector, message) = line.split_once('\0')?;
            let index = selector
                .strip_prefix("stash@{")?
                .strip_suffix('}')?
                .parse()
                .ok()?;
            let label = message
                .split_once(STASH_PREFIX)
                .map(|(_, label)| label.trim());
            let is_paseo = label.is_some();
            if paseo_only && !is_paseo {
                return None;
            }
            Some(StashEntry {
                index,
                message: message.to_owned(),
                branch: RequiredNullable(label.filter(|s| !s.is_empty()).map(str::to_owned)),
                is_paseo,
            })
        })
        .collect())
}

fn operation_base<'a>(
    facts: &'a GitFacts,
    requested: Option<&'a str>,
    missing: &str,
) -> Result<&'a str, CheckoutError> {
    if facts.is_paseo_owned_worktree
        && let Some(stored) = facts.base_ref_exact.as_deref()
    {
        if let Some(name) = requested
            && name != stored
            && name.strip_prefix("origin/").unwrap_or(name) != branch_name_from_ref(stored)
        {
            return Err(unknown(format!(
                "Base ref mismatch: stored {stored}, requested {name}"
            )));
        }
        return Ok(stored);
    }
    requested
        .or(facts.base_ref.as_deref())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| unknown(missing))
}

fn merge_source(git: &GitCli, require_clean: bool) -> Result<String, CheckoutError> {
    if require_clean && dirty(git.cwd())? {
        return Err(unknown("Working directory has uncommitted changes."));
    }
    current_branch(git).ok_or_else(|| unknown("Unable to determine current branch for merge"))
}

fn base_worktree(cwd: &Path, branch: &str) -> Result<Option<String>, CheckoutError> {
    let listing = run_git(cwd, &["worktree", "list", "--porcelain", "-z"])?;
    let target = format!("branch refs/heads/{branch}");
    let mut root = None;
    for field in listing.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            root = Some(path);
        } else if field == target {
            return Ok(root.map(str::to_owned));
        }
    }
    Ok(None)
}

fn merge_ref(
    cwd: &Path,
    source: &str,
    target: &str,
    squash: bool,
    from_base: bool,
) -> Result<(), CheckoutError> {
    // Never abort an unrelated in-progress conflict.
    if !run_git(cwd, &["ls-files", "-u"])?.is_empty() {
        return Err(unknown("Working directory has unmerged files."));
    }
    let clean_squash = squash && !dirty(cwd)?;
    let mut args = vec!["merge"];
    if squash {
        args.push("--squash");
    }
    args.extend(["--", source]);
    if let Err(error) = run_git(cwd, &args) {
        if run_git(cwd, &["ls-files", "-u"])?.is_empty() {
            return Err(error);
        }
        // --squash doesn't write MERGE_HEAD. Restore the index and working
        // tree only if they were clean before starting this operation.
        if run_git(cwd, &["merge", "--abort"]).is_err() && clean_squash {
            run_git(cwd, &["reset", "--merge", "HEAD"])?;
        }
        let suffix = if from_base {
            ". Please merge manually."
        } else {
            ""
        };
        return Err(CheckoutError {
            code: CheckoutErrorCode::MergeConflict,
            message: format!("Merge conflict while merging {source} into {target}{suffix}"),
        });
    }
    if squash {
        run_git(
            cwd,
            &[
                "commit",
                "-m",
                &format!("Squash merge {source} into {target}"),
            ],
        )?;
    }
    Ok(())
}

enum MergeBase {
    Branch(String),
    Exact(String),
}

fn resolve_base(git: &GitCli, refs: &RefSnapshot, base: &str) -> Result<MergeBase, CheckoutError> {
    let missing = || unknown(format!("Base ref not found: {base}"));
    let commit = |name: &str| {
        git.stdout(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ])
    };
    if base.starts_with("refs/tags/") {
        return commit(base)
            .map(|_| MergeBase::Exact(base.to_owned()))
            .ok_or_else(missing);
    }
    if base.starts_with("refs/") {
        return refs
            .refs
            .contains(base)
            .then(|| MergeBase::Exact(base.to_owned()))
            .ok_or_else(missing);
    }
    let remote = format!("refs/remotes/{base}");
    if refs.refs.contains(&remote) {
        return Ok(MergeBase::Exact(remote));
    }
    let name = branch_name_from_ref(base);
    if refs.refs.contains(&format!("refs/heads/{name}"))
        || remote_branch(refs, &name).is_some()
        || refs.tracked(&name).is_some()
    {
        return Ok(MergeBase::Branch(name));
    }
    let tag = format!("refs/tags/{base}");
    if git.stdout(&["check-ref-format", &tag]).is_some() && commit(&tag).is_some() {
        return Ok(MergeBase::Exact(tag));
    }
    if (4..=64).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return commit(base).map(MergeBase::Exact).ok_or_else(missing);
    }
    Err(missing())
}

pub(super) fn merge(
    cwd: &str,
    payload: &CheckoutMergeRequestPayload,
    facts: &GitFacts,
) -> Result<String, CheckoutError> {
    let git = GitCli::new(Path::new(cwd));
    let squash = match &payload.strategy {
        None | Some(CheckoutMergeStrategy::Merge) => false,
        Some(CheckoutMergeStrategy::Squash) => true,
        Some(CheckoutMergeStrategy::Other(value)) => {
            return Err(unknown(format!(
                "Invalid strategy: expected merge or squash, received {value}"
            )));
        }
    };
    let current = merge_source(&git, payload.require_clean_target.unwrap_or(false))?;
    let base = operation_base(
        facts,
        payload.base_ref.as_deref(),
        "Base branch is required for merge",
    )?;
    let target = match resolve_base(&git, &refs(git.cwd())?, base)? {
        MergeBase::Branch(name) => name,
        MergeBase::Exact(reference)
            if reference.starts_with("refs/heads/")
                || reference.starts_with("refs/remotes/origin/") =>
        {
            branch_name_from_ref(&reference)
        }
        MergeBase::Exact(_) => {
            return Err(unknown(format!(
                "No local merge target is recorded for base ref {base}"
            )));
        }
    };
    let original = stored_branch_name(&git, &current);
    if target == original {
        return Err(unknown("Cannot merge a branch into itself"));
    }
    let linked = base_worktree(git.cwd(), &target)?;
    let root = linked.as_deref().unwrap_or(&facts.repo_root);
    let path = Path::new(root);
    checkout(&GitCli::new(path), &target, false)?;

    let outcome = merge_ref(path, &current, &target, squash, false);
    if linked.is_none() {
        let restored = run_git(path, &["checkout", &original, "--"]);
        outcome?;
        restored?;
    } else {
        outcome?;
    }
    Ok(root.to_owned())
}

fn most_ahead(git: &GitCli, base: &str) -> Result<String, CheckoutError> {
    let refs = refs(git.cwd())?;
    let name = match resolve_base(git, &refs, base)? {
        MergeBase::Exact(reference) => return Ok(reference),
        MergeBase::Branch(name) => name,
    };
    validate_branch(git, &name)?;
    let origin = format!("refs/remotes/origin/{name}");
    if let Some(tracked) = refs.tracked(&name)
        && tracked != origin
    {
        return Ok(tracked);
    }
    let local = format!("refs/heads/{name}");
    if !refs.refs.contains(&local) {
        return remote_branch(&refs, &name)
            .ok_or_else(|| unknown(format!("Base ref not found: {base}")));
    }
    if refs.refs.contains(&origin) {
        let counts = run_git(
            git.cwd(),
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{local}...{origin}"),
            ],
        )?;
        let mut counts = counts
            .split_whitespace()
            .filter_map(|s| s.parse::<u64>().ok());
        if let (Some(left), Some(right)) = (counts.next(), counts.next())
            && right > left
        {
            return Ok(format!("origin/{name}"));
        }
    }
    Ok(name)
}

pub(super) fn merge_from_base(
    cwd: &str,
    payload: &CheckoutMergeFromBaseRequestPayload,
    facts: &GitFacts,
) -> Result<(), CheckoutError> {
    let git = GitCli::new(Path::new(cwd));
    let current = merge_source(&git, payload.require_clean_target.unwrap_or(true))?;
    let base = operation_base(
        facts,
        payload.base_ref.as_deref(),
        "Unable to determine base branch for merge",
    )?;
    let base = facts
        .default_base_ref
        .as_deref()
        .filter(|reference| {
            !facts.is_paseo_owned_worktree
                && reference.starts_with("refs/remotes/")
                && !reference.starts_with("refs/remotes/origin/")
                && branch_name_from_ref(reference) == base
        })
        .unwrap_or(base);
    let best = most_ahead(&git, base)?;
    if best == current {
        return Ok(());
    }
    merge_ref(git.cwd(), &best, &current, false, true)
}

pub(super) fn pr_base<'a>(
    facts: &'a GitFacts,
    requested: Option<&'a str>,
) -> Result<(&'a str, String), CheckoutError> {
    let base = operation_base(facts, requested, "Unable to determine base branch for PR")?;
    if base.starts_with("refs/tags/")
        || ((40..=64).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(unknown(format!(
            "No target branch is recorded for base ref {base}"
        )));
    }
    Ok((base, branch_name_from_ref(base)))
}
