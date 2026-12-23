//! Placement and rollback for an imported provider session.
use super::{
    AgentService, SessionContext, WorkspaceInheritance, WorkspaceServiceInner,
    WorkspaceUpdatePublisher, archive::ARCHIVE_MARKER, generate_workspace_id, iso8601_utc_now,
    project_add::find_workspace_for_directory, provision_directory_workspace,
    resolve_directory_path,
};
use paseo_core::{
    agent_storage::AgentStorage, registry::WorkspaceRegistry, storage_json::OptionalNullable,
};
use paseo_core::{paths::normalize_path_for_identity, registry::ProjectRecord};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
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
    project_id: Option<String>,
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
                if let Some(project_id) = &workspace.project_id {
                    inner
                        .projects
                        .get(project_id)
                        .map_err(|e| e.to_string())?
                        .filter(|p| p.archived_at.as_option().is_none())
                        .ok_or_else(|| format!("Project not found: {project_id}"))?;
                }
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
                existing.as_ref().and_then(|w| w.project_id.as_deref()),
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
                    .find(|p| Some(&p.project_id) == workspace.project_id.as_ref()),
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
        let directory = self.publisher.inner.paseo_home.join("agents");
        let plan = RollbackPlan {
            workspace_id: id.clone(),
            stamp: stamp.to_owned(),
            agent_ids: self.exact_agents.clone(),
        };
        spawn_blocking(move || {
            let activation = registry.update_with(&id, |w| {
                w.metadata.remove(ARCHIVE_MARKER);
                w.archived_at = None.into();
                w.updated_at = iso8601_utc_now();
            });
            if let Err(error) = &activation
                && !plan.agent_ids.is_empty()
            {
                plan.rollback(&directory, &storage)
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
        let Some(project_id) = &self.project_id else {
            return Ok(());
        };
        if inner
            .workspaces
            .list_active()?
            .iter()
            .any(|w| w.project_id.as_ref() == Some(project_id))
        {
            return Ok(());
        }
        match self.previous {
            Some(previous) if previous.archived_at.as_option().is_some() => {
                inner.projects.upsert(previous)?
            }
            None => {
                inner.projects.remove(project_id)?;
            }
            _ => {}
        }
        Ok(())
    }
}

// Exact matches all shared the workspace's original archive timestamp.
#[derive(serde::Serialize, serde::Deserialize)]
struct RollbackPlan {
    workspace_id: String,
    stamp: String,
    agent_ids: Vec<String>,
}

const JOURNAL_PREFIX: &str = ".import-";

impl RollbackPlan {
    fn persist(&self, directory: &Path) -> io::Result<PathBuf> {
        // AgentStorage treats every .json file here as an agent.
        let path = directory.join(format!("{JOURNAL_PREFIX}{}.rollback", uuid::Uuid::new_v4()));
        let temp = path.with_extension("tmp");
        let mut file = fs::File::create_new(&temp)?;
        let result = (|| -> io::Result<()> {
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &path)
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(temp);
            return Err(error);
        }
        #[cfg(unix)]
        fs::File::open(directory)?.sync_all()?;
        Ok(path)
    }

    fn restore(&self, storage: &AgentStorage) -> io::Result<()> {
        restore_archive_stamps(&self.agent_ids, |id| {
            storage
                .update_with(id, |agent| {
                    if agent.workspace_id.as_ref() == Some(&self.workspace_id)
                        && agent.archived_at.as_option().is_none()
                    {
                        agent.archived_at = OptionalNullable::Value(self.stamp.clone());
                    }
                })
                .map(|_| ())
        })
    }

    fn rollback(&self, directory: &Path, storage: &AgentStorage) -> io::Result<()> {
        let journal = self.persist(directory);
        // Even if journaling fails, still attempt every write as before.
        let restored = self.restore(storage);
        match (journal, restored) {
            (Ok(path), Ok(())) => fs::remove_file(path),
            (Err(error), Err(restore)) => Err(io::Error::other(format!("{error}; {restore}"))),
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    }
}

fn settle_one(
    path: &Path,
    storage: &AgentStorage,
    workspaces: &WorkspaceRegistry,
) -> io::Result<()> {
    let plan: RollbackPlan = serde_json::from_slice(&fs::read(path)?)?;
    // A retry may already have activated or re-archived this workspace.
    if let Some(workspace) = workspaces.get(&plan.workspace_id)?
        && workspace.archived_at.as_option() == Some(&plan.stamp)
    {
        plan.restore(storage)?;
    }
    fs::remove_file(path)
}

pub(super) fn settle(directory: &Path, storage: &AgentStorage, workspaces: &WorkspaceRegistry) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            eprintln!("Warning: cannot scan import rollbacks: {error}");
            return;
        }
    };
    for entry in entries {
        let result = entry.and_then(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(JOURNAL_PREFIX) && name.ends_with(".rollback") {
                settle_one(&entry.path(), storage, workspaces)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("Warning: failed to settle import rollback: {error}");
        }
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
    fn startup_finishes_interrupted_import_rollback() {
        use paseo_core::{
            agent_storage::StoredAgentRecord,
            registry::{WorkspaceKind, create_workspace_record},
        };

        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join("agents");
        let storage = AgentStorage::new(&directory);
        let workspaces = WorkspaceRegistry::new(home.path().join("workspaces.json"));
        let stamp = iso8601_utc_now();
        let mut workspace = create_workspace_record(
            "project".to_owned(),
            "/repo".into(),
            WorkspaceKind::Directory,
            "repo".into(),
            stamp.clone(),
        );
        workspace.archived_at = Some(stamp.clone()).into();
        let plan = RollbackPlan {
            workspace_id: workspace.workspace_id.clone(),
            stamp: stamp.clone(),
            agent_ids: vec!["first".into(), "second".into()],
        };
        workspaces.upsert(workspace).unwrap();
        for id in &plan.agent_ids {
            let mut agent = StoredAgentRecord::minimal(id, "codex", "/repo", &stamp);
            agent.workspace_id = Some(plan.workspace_id.clone());
            if id == "first" {
                agent.archived_at = OptionalNullable::Value(stamp.clone());
            }
            storage.upsert(agent).unwrap();
        }
        let path = plan.persist(&directory).unwrap();
        settle(&directory, &AgentStorage::new(&directory), &workspaces);

        let reopened = AgentStorage::new(&directory);
        for id in &plan.agent_ids {
            let agent = reopened.get(id).unwrap().unwrap();
            assert_eq!(agent.archived_at.as_option(), Some(&stamp));
        }
        assert!(!path.exists());
    }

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
