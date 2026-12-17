//! Placement and rollback for an imported provider session.
use super::{
    AgentService, SessionContext, WorkspaceInheritance, WorkspaceServiceInner,
    WorkspaceUpdatePublisher, archive::ARCHIVE_MARKER, generate_workspace_id, iso8601_utc_now,
    project_add::find_workspace_for_directory, provision_directory_workspace,
    resolve_directory_path,
};
use paseo_core::{paths::normalize_path_for_identity, registry::ProjectRecord};
use std::{io, path::Path};
use tokio::{
    sync::{MutexGuard, watch},
    task::spawn_blocking,
};

pub(crate) struct Target<'a> {
    pub(crate) workspace_id: String,
    pub(crate) cwd: String,
    pub(crate) recovered: bool,
    recovery: Option<(AgentService, String, bool)>,
    exact_agents: Vec<String>,
    publisher: &'a WorkspaceUpdatePublisher,
    _creation: watch::Sender<()>,
    // Keep tentative allocations out of fetch+subscribe until registration or rollback.
    _provisioning: Option<MutexGuard<'a, ()>>,
    allocation: Option<Allocation>,
}

struct Allocation {
    project_id: String,
    previous: Option<ProjectRecord>,
}

pub(crate) async fn resolve<'a>(
    publisher: &'a WorkspaceUpdatePublisher,
    agents: &AgentService,
    cwd: &str,
    workspace_id: Option<&str>,
    new_workspace: bool,
) -> Result<Target<'a>, String> {
    let provisioning = publisher.inner.operation_lock.lock().await;
    let inner = publisher.inner.clone();
    let cwd = cwd.to_owned();
    let requested = workspace_id.map(str::to_owned);
    let (workspace_id, cwd, creation, allocation, recovered, exact_agents) =
        spawn_blocking(move || {
            let cwd = resolve_directory_path(&cwd);
            let existing = if requested.is_none() {
                find_workspace_for_directory(&inner, &cwd)?
            } else {
                None
            };
            let selected = requested.as_deref().or_else(|| {
                existing
                    .as_ref()
                    .filter(|_| !new_workspace)
                    .map(|w| w.workspace_id.as_str())
            });
            if let Some(id) = selected {
                let creation = inner.archives.track_creation(id);
                let workspace = inner
                    .workspaces
                    .get(id)
                    .map_err(|e| e.to_string())?
                    .filter(|w| requested.is_none() || w.archived_at.as_option().is_none())
                    .ok_or_else(|| format!("Workspace not found: {id}"))?;
                let project_id = &workspace.project_id;
                inner
                    .projects
                    .get(project_id)
                    .map_err(|e| e.to_string())?
                    .filter(|p| p.archived_at.as_option().is_none())
                    .ok_or_else(|| format!("Project not found: {project_id}"))?;
                if normalize_path_for_identity(&workspace.cwd) != normalize_path_for_identity(&cwd)
                {
                    return Err(format!("Import cwd does not match workspace: {id}"));
                }
                let mut exact_agents = Vec::new();
                let recovered = if let Some(stamp) = workspace.archived_at.as_option() {
                    // Registration and restoration may already have cleared every exact match.
                    let retry = inner
                        .import_retries
                        .lock()
                        .unwrap()
                        .get(id)
                        .filter(|(previous, _)| previous == stamp)
                        .map(|(_, legacy)| *legacy);
                    let marked = workspace.metadata.contains_key(ARCHIVE_MARKER);
                    if !marked && retry != Some(true) {
                        // Capture before registration can clear the last matching stamp.
                        exact_agents = inner
                            .agents
                            .list_by_workspace(id)
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .filter(|agent| agent.archived_at.as_option() == Some(stamp))
                            .map(|agent| agent.id)
                            .collect();
                    }
                    let allow_fallback = retry.unwrap_or(!marked && exact_agents.is_empty());
                    Some((stamp.clone(), allow_fallback))
                } else {
                    None
                };
                return Ok((
                    workspace.workspace_id,
                    cwd,
                    creation,
                    None,
                    recovered,
                    exact_agents,
                ));
            }
            if !Path::new(&cwd).is_dir() {
                return Err(format!(
                    "Working directory does not exist or is not a directory: {cwd}"
                ));
            }
            let projects = inner.projects.list_all().map_err(|e| e.to_string())?;
            let id = generate_workspace_id();
            let creation = inner.archives.track_creation(&id);
            let (workspace, _) = provision_directory_workspace(
                &inner,
                &cwd,
                existing.as_ref().map(|w| w.project_id.as_str()),
                None,
                None,
                WorkspaceInheritance {
                    inherit_worktree_project: new_workspace,
                    parent: None,
                    background: false,
                },
                &id,
            )
            .map_err(|e| e.message)?;
            let allocation = Allocation {
                previous: projects
                    .into_iter()
                    .find(|p| p.project_id == workspace.project_id),
                project_id: workspace.project_id,
            };
            Ok((id, cwd, creation, Some(allocation), None, Vec::new()))
        })
        .await
        .map_err(|e| e.to_string())??;
    let recovered_workspace = recovered.is_some();
    Ok(Target {
        recovered: recovered_workspace,
        exact_agents,
        recovery: recovered.map(|(stamp, legacy)| (agents.clone(), stamp, legacy)),
        workspace_id,
        cwd,
        publisher,
        _creation: creation,
        _provisioning: (allocation.is_some() || recovered_workspace).then_some(provisioning),
        allocation,
    })
}

impl Target<'_> {
    pub(crate) fn remember_recovery(&self) {
        if let Some((_, stamp, legacy)) = &self.recovery {
            self.publisher
                .inner
                .import_retries
                .lock()
                .unwrap()
                .insert(self.workspace_id.clone(), (stamp.clone(), *legacy));
        }
    }

    async fn recover(
        &self,
        agents: &AgentService,
        stamp: &str,
        legacy: bool,
    ) -> Result<(), String> {
        let workspace_id = self.workspace_id.as_str();
        // Keep the archive stamp available for retries until all agents are restored.
        agents
            .restore_workspace_agents(workspace_id, stamp, legacy, true)
            .await?;
        let registry = self.publisher.inner.workspaces.clone();
        let id = workspace_id.to_owned();
        let storage = self.publisher.agent_storage();
        let exact_agents = self.exact_agents.clone();
        let stamp = stamp.to_owned();
        spawn_blocking(move || {
            let activation = registry.update_with(&id, |w| {
                w.metadata.remove(ARCHIVE_MARKER);
                w.archived_at = None.into();
                w.updated_at = iso8601_utc_now();
            });
            if let Err(error) = &activation {
                // A restarted daemon has no retry cache. Restore only original matches.
                restore_archive_stamps(&exact_agents, |agent_id| {
                    storage
                        .update_with(agent_id, |agent| {
                            if agent.workspace_id.as_deref() == Some(&id)
                                && agent.archived_at.as_option().is_none()
                            {
                                agent.archived_at =
                                    paseo_core::storage_json::OptionalNullable::Value(
                                        stamp.clone(),
                                    );
                            }
                        })
                        .map(|_| ())
                })
                .map_err(|rollback| io::Error::other(format!("{error}; {rollback}")))?;
            }
            activation
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Workspace not found: {workspace_id}"))?;
        self.publisher
            .inner
            .import_retries
            .lock()
            .unwrap()
            .remove(workspace_id);
        self.publisher.publish_upsert(workspace_id).await;
        agents.publish_active_workspace_agents(workspace_id).await
    }

    pub(crate) async fn publish(self, ctx: &SessionContext) -> Result<(), String> {
        if let Some((agents, stamp, legacy)) = &self.recovery {
            self.recover(agents, stamp, *legacy).await?;
        }
        self.publisher
            .publish_status(&self.workspace_id, self.allocation.is_some().then_some(ctx))
            .await;
        Ok(())
    }

    pub(crate) async fn rollback(self) {
        let Some(allocation) = self.allocation else {
            return;
        };
        let inner = self.publisher.inner.clone();
        let id = self.workspace_id;
        let result = spawn_blocking(move || allocation.rollback(&inner, &id)).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("Failed to roll back import workspace: {error}"),
            Err(error) => eprintln!("Import workspace rollback task failed: {error}"),
        }
    }
}

impl Allocation {
    fn rollback(self, inner: &WorkspaceServiceInner, id: &str) -> io::Result<()> {
        inner.workspaces.remove(id)?;
        if inner
            .workspaces
            .list_active()?
            .iter()
            .any(|w| w.project_id == self.project_id)
        {
            return Ok(());
        }
        match self.previous {
            Some(previous) if previous.archived_at.as_option().is_some() => {
                inner.projects.upsert(previous)?
            }
            None => {
                inner.projects.remove(&self.project_id)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn restore_archive_stamps(
    ids: &[String],
    mut write: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let mut failures = Vec::new();
    for id in ids {
        if let Err(error) = write(id) {
            failures.push(format!("failed to restore archive stamp for {id}: {error}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failures.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_remaining_stamps_after_first_write_fails() {
        let ids = ["first", "second", "third"].map(String::from);
        let mut restored = Vec::new();
        let error = restore_archive_stamps(&ids, |id| {
            if id == "first" {
                return Err(io::Error::other("write failed"));
            }
            restored.push(id.to_owned());
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("first: write failed"));
        assert_eq!(restored, ["second", "third"]);
    }
}
