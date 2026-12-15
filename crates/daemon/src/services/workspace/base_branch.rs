//! Change the comparison base without checking out or rebasing the worktree.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use paseo_core::registry::{WorkspaceRecord, WorkspaceRegistry};
use paseo_core::workspace_provisioning::update_paseo_worktree_base;
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceBaseBranchSetRequestPayload,
    WorkspaceBaseBranchSetResponsePayload,
};

use super::worktree::{RefSnapshot, git_stdout};
use super::{SessionContext, WorkspaceService, iso8601_utc_now};

const UNAVAILABLE: &str = "Workspace is unavailable";

impl WorkspaceService {
    pub(crate) async fn handle_base_branch_set(
        &self,
        ctx: &SessionContext,
        request: WorkspaceBaseBranchSetRequestPayload,
    ) {
        let result = self
            .set_base_branch(request.workspace_id.clone(), request.base_ref)
            .await;
        let (base_ref, error) = match result {
            Ok(reference) => (Some(reference), None),
            Err(error) => (None, Some(error.to_string())),
        };
        ctx.send_session(SessionOutboundMessage::WorkspaceBaseBranchSetResponse {
            payload: Box::new(WorkspaceBaseBranchSetResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                accepted: error.is_none(),
                base_ref: base_ref.into(),
                error: error.into(),
            }),
        })
        .await;
    }

    async fn set_base_branch(&self, id: String, requested: String) -> io::Result<String> {
        let registry = self.inner.workspaces.clone();
        let (id, cwd) = tokio::task::spawn_blocking(move || {
            let workspace = registry
                .get(&id)?
                .filter(|w| w.archived_at.as_option().is_none())
                .ok_or_else(|| io::Error::other(UNAVAILABLE))?;
            Ok::<_, io::Error>((id, workspace.cwd))
        })
        .await??;
        let snapshot = self.inner.git.refresh_git(&cwd, None).await;
        let facts = snapshot
            .git
            .as_ref()
            .ok_or_else(|| io::Error::other("Workspace is not a Git checkout"))?;
        if !facts.is_paseo_owned_worktree {
            return Err(io::Error::other("Workspace is not a Paseo worktree"));
        }
        let root = facts.repo_root.clone();
        let guard = self.inner.base_branch_locks.lock(root.clone()).await;
        let registry = self.inner.workspaces.clone();
        // Keep the lock even if the RPC is cancelled during a blocking write.
        let (_guard, reference, records) = tokio::task::spawn_blocking(move || {
            let root = Path::new(&root).canonicalize()?;
            let records: Vec<_> = registry
                .list_active()?
                .into_iter()
                .filter(|w| {
                    w.workspace_id == id
                        || Path::new(w.worktree_root.as_deref().unwrap_or(&w.cwd))
                            .canonicalize()
                            .is_ok_and(|path| path == root)
                })
                .collect();
            if !records.iter().any(|w| w.workspace_id == id && w.cwd == cwd) {
                return Err(io::Error::other(UNAVAILABLE));
            }
            let reference = resolve_base(&root, requested.trim())?;
            update_paseo_worktree_base(&root, &reference, || {
                update_records(&registry, &records, &reference)
            })?;
            Ok((guard, reference, records))
        })
        .await??;

        let cwds: HashSet<_> = records.iter().map(|w| w.cwd.as_str()).collect();
        for cwd in cwds {
            // The change sink publishes both workspace and checkout events.
            // A different exact ref can still have the same display name.
            let before = self.inner.git.cached(cwd);
            let after = self.inner.git.refresh_git(cwd, None).await;
            if before.as_ref() == Some(&after) {
                for workspace in records.iter().filter(|w| w.cwd == cwd) {
                    self.update_publisher()
                        .publish_upsert(&workspace.workspace_id)
                        .await;
                }
            }
        }
        Ok(reference)
    }
}

fn update_records(
    registry: &WorkspaceRegistry,
    records: &[WorkspaceRecord],
    reference: &str,
) -> io::Result<()> {
    let now = iso8601_utc_now();
    for (index, record) in records.iter().enumerate() {
        let result = registry
            .update_with(&record.workspace_id, |latest| {
                if latest.archived_at.as_option().is_none() && latest.cwd == record.cwd {
                    latest.base_branch = Some(reference.to_owned());
                    latest.updated_at.clone_from(&now);
                }
            })
            .and_then(|updated| {
                updated
                    .filter(|w| w.archived_at.as_option().is_none() && w.cwd == record.cwd)
                    .ok_or_else(|| io::Error::other(UNAVAILABLE))
            });
        if let Err(error) = result {
            for old in &records[..index] {
                let _ = registry.update_with(&old.workspace_id, |latest| {
                    latest.base_branch.clone_from(&old.base_branch);
                    if latest.updated_at == now {
                        latest.updated_at.clone_from(&old.updated_at);
                    }
                });
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Upstream resolveBaseRefInput. Only branches, tags and hexadecimal IDs
/// qualify, never arbitrary revision expressions.
fn resolve_base(root: &Path, requested: &str) -> io::Result<String> {
    if requested.is_empty() {
        return Err(io::Error::other("Base branch is required"));
    }
    let missing = || io::Error::other(format!("Base branch not found: {requested}"));
    if requested == "HEAD"
        || requested.ends_with("/HEAD")
        || requested.contains("..")
        || requested.contains("@{")
    {
        return Err(missing());
    }
    let refs = RefSnapshot::read(root)?;
    let commit = |reference: &str| {
        git_stdout(
            root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )
        .ok()
        .map(|s| s.trim().to_owned())
    };
    if requested.starts_with("refs/") {
        if refs.refs.contains(requested)
            || (requested.starts_with("refs/tags/") && commit(requested).is_some())
        {
            return Ok(requested.to_owned());
        }
        return Err(missing());
    }
    let remote = format!("refs/remotes/{requested}");
    if refs.refs.contains(&remote)
        && refs
            .remotes
            .iter()
            .any(|r| requested.starts_with(&format!("{r}/")))
    {
        return Ok(remote);
    }
    let local = format!("refs/heads/{requested}");
    if let Some(reference) = refs
        .tracked(requested)
        .or_else(|| refs.remote_for_branch(requested))
        .or_else(|| refs.refs.get(&local).cloned())
    {
        return Ok(reference);
    }
    let tag = format!("refs/tags/{requested}");
    if commit(&tag).is_some() {
        return Ok(tag);
    }
    if (4..=64).contains(&requested.len()) && requested.bytes().all(|b| b.is_ascii_hexdigit()) {
        return commit(requested).ok_or_else(missing);
    }
    Err(missing())
}
