use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{SessionContext, WorkspaceService};
use crate::services::process::BoundedProcessRunner;
use paseo_core::workspace_provisioning::{GitClient, expand_tilde, fixed_locale_compare};
use paseo_protocol::{
    BranchDetail, BranchSuggestionsRequestPayload, BranchSuggestionsResponsePayload,
    SessionOutboundMessage, ValidateBranchRequestPayload, ValidateBranchResponsePayload,
};

async fn query<T: Default + Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> (T, Option<String>) {
    match tokio::task::spawn_blocking(operation)
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
    {
        Ok(value) => (value, None),
        Err(error) => (T::default(), Some(error.to_string())),
    }
}

impl WorkspaceService {
    pub(crate) async fn handle_validate_branch(
        &self,
        ctx: &SessionContext,
        request: ValidateBranchRequestPayload,
    ) {
        let (resolved, error) =
            query(move || validate_branch(&request.cwd, &request.branch_name)).await;
        ctx.send_session(SessionOutboundMessage::ValidateBranchResponse {
            payload: Box::new(ValidateBranchResponsePayload {
                request_id: request.request_id,
                exists: resolved.is_some(),
                is_remote: resolved.as_ref().is_some_and(|(_, remote)| *remote),
                resolved_ref: resolved.map(|(name, _)| name).into(),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_branch_suggestions(
        &self,
        ctx: &SessionContext,
        request: BranchSuggestionsRequestPayload,
    ) {
        let (details, error) = query(move || {
            branches(
                &request.cwd,
                request.query.as_deref().unwrap_or_default(),
                request.limit.map_or(50, |n| n.get() as usize),
                request.ref_mode.is_some(),
            )
        })
        .await;
        ctx.send_session(SessionOutboundMessage::BranchSuggestionsResponse {
            payload: Box::new(BranchSuggestionsResponsePayload {
                request_id: request.request_id,
                branches: details.iter().map(|d| d.name.clone()).collect(),
                branch_details: Some(details),
                error: error.into(),
            }),
        })
        .await;
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let result = crate::services::process::run_bounded(
        Path::new("git"),
        args,
        cwd,
        &[("GIT_OPTIONAL_LOCKS", "0"), ("GIT_NO_LAZY_FETCH", "1")],
        None,
        Duration::from_secs(10),
    )?;
    if result.success {
        Ok(result.stdout)
    } else {
        Err(io::Error::other(result.stderr.trim().to_owned()))
    }
}

fn repository(cwd: &str) -> io::Result<PathBuf> {
    let path = PathBuf::from(expand_tilde(cwd));
    git_stdout(&path, &["rev-parse", "--git-dir"])
        .map_err(|_| io::Error::other(format!("Not a git repository: {}", path.display())))?;
    Ok(path)
}

fn normalized(name: &str) -> Option<&str> {
    let name = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/remotes/"))
        .unwrap_or(name);
    let name = name.strip_prefix("origin/").unwrap_or(name);
    (!matches!(name, "" | "HEAD" | "origin")).then_some(name)
}

fn validate_branch(cwd: &str, branch: &str) -> io::Result<Option<(String, bool)>> {
    if branch.is_empty()
        || branch.contains("..")
        || !branch
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
    {
        return Err(io::Error::other(format!("Invalid branch: {branch}")));
    }
    let cwd = repository(cwd)?;
    let Some(name) = normalized(branch) else {
        return Ok(None);
    };
    let git = GitClient {
        runner: BoundedProcessRunner {
            timeout: Duration::from_secs(10),
        },
    };
    if git.local_branch_exists(&cwd, name)? {
        return Ok(Some((name.to_owned(), false)));
    }
    let remote = format!("origin/{name}");
    Ok(git
        .ref_exists(&cwd, &format!("refs/remotes/{remote}"))?
        .then_some((remote, true)))
}

#[derive(Default)]
struct Branch {
    date: i64,
    local: Option<String>,
    remote: Option<String>,
}

fn divergence(cwd: &Path, name: &str, branch: &Branch) -> Option<(u64, u64)> {
    if branch.local.as_ref()? == branch.remote.as_ref()? {
        return Some((0, 0));
    }
    let range = format!("refs/heads/{name}...refs/remotes/origin/{name}");
    let output = git_stdout(cwd, &["rev-list", "--left-right", "--count", &range]).ok()?;
    let mut counts = output.split_whitespace();
    Some((counts.next()?.parse().ok()?, counts.next()?.parse().ok()?))
}

fn branches(cwd: &str, raw: &str, limit: usize, exact: bool) -> io::Result<Vec<BranchDetail>> {
    let cwd = repository(cwd)?;
    let raw = raw.trim().to_lowercase();
    let needle = if exact {
        &raw
    } else {
        normalized(&raw).unwrap_or(&raw)
    };
    let refs = git_stdout(
        &cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)%09%(objectname)",
            "refs/heads",
            if exact {
                "refs/remotes"
            } else {
                "refs/remotes/origin/"
            },
        ],
    )?;
    let mut grouped = HashMap::<&str, Branch>::new();
    for line in refs.lines() {
        let mut fields = line.split('\t');
        let (Some(reference), Some(date), Some(oid)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let name = if exact {
            if reference.ends_with("/HEAD") {
                continue;
            }
            reference
        } else if let Some(name) = normalized(reference) {
            name
        } else {
            continue;
        };
        if !name.to_lowercase().contains(needle) {
            continue;
        }
        let branch = grouped.entry(name).or_default();
        branch.date = branch.date.max(date.parse().unwrap_or_default());
        if reference.starts_with("refs/heads/") {
            branch.local = Some(oid.to_owned())
        } else {
            branch.remote = Some(oid.to_owned())
        }
    }
    let mut matches: Vec<_> = grouped.into_iter().collect();
    let prefix =
        |name: &str| !exact && !needle.is_empty() && name.to_lowercase().starts_with(needle);
    matches.sort_by(|(left, a), (right, b)| {
        prefix(right)
            .cmp(&prefix(left))
            .then_with(|| b.date.cmp(&a.date))
            .then_with(|| fixed_locale_compare(left, right))
            .then_with(|| left.cmp(right))
    });
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(name, b)| {
            let (local_ahead, local_behind) = divergence(&cwd, name, &b).unzip();
            BranchDetail {
                name: name.to_owned(),
                committer_date: b.date.into(),
                has_local: Some(b.local.is_some()),
                has_remote: Some(b.remote.is_some()),
                local_ahead,
                local_behind,
            }
        })
        .collect())
}
