//! Project mutations share the workspace registry, operation lock and event publisher.
use paseo_core::registry::ProjectRecord;
use paseo_protocol::{
    ProjectIcon, ProjectIconGetRequest, ProjectIconGetResponsePayload, ProjectIconRequest,
    ProjectIconResponsePayload, ProjectIconSetRequest, ProjectIconSetResponsePayload,
    ProjectIconSource, ProjectRemoveRequest, ProjectRemoveResponsePayload, ProjectRenameRequest,
    ProjectRenameResponsePayload, SessionOutboundMessage, WorkspaceProjectDescriptor,
};
use std::path::Path;

use super::archive::ProjectRemoval;
use super::{WorkspaceService, WorkspaceServiceInner, project_descriptor, publish_project};
use crate::router::{SessionContext, iso8601_utc_now};
use crate::services::DaemonServices;

#[path = "project_icon.rs"]
pub(crate) mod icon;

pub(super) fn icon_revision(home: &Path, project: &ProjectRecord) -> String {
    match icon::resolve(home, project) {
        Some((source, icon)) => icon::revision(source, &icon),
        None => match &project.custom_icon_revision {
            Some(revision) => format!("custom:none:{revision}"),
            None => "automatic:none:v1".to_owned(),
        },
    }
}

fn active_project(inner: &WorkspaceServiceInner, id: &str) -> Result<ProjectRecord, String> {
    inner
        .projects
        .get(id)
        .map_err(|e| e.to_string())?
        .filter(|p| p.archived_at.as_option().is_none())
        .ok_or_else(|| "Project not found".to_owned())
}

impl WorkspaceService {
    async fn edit_project(
        &self,
        id: &str,
        edit: impl FnOnce(&Path, &mut ProjectRecord) -> Result<(), String> + Send + 'static,
    ) -> Result<WorkspaceProjectDescriptor, String> {
        let inner = self.inner.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut project = active_project(&inner, &id)?;
            edit(&inner.paseo_home, &mut project)?;
            let updated = inner
                .projects
                .update_with(&id, |p| {
                    p.custom_name = project.custom_name;
                    p.custom_icon_revision = project.custom_icon_revision;
                    p.updated_at = iso8601_utc_now();
                })
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Project not found".to_owned())?;
            Ok(project_descriptor(&inner.paseo_home, &updated))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn project_changed(&self, descriptor: WorkspaceProjectDescriptor) {
        let id = descriptor.project_id.clone();
        publish_project(&self.inner, &id, Some(descriptor)).await;
        let registry = self.inner.workspaces.clone();
        let Ok(Ok(workspaces)) = tokio::task::spawn_blocking(move || registry.list_active()).await
        else {
            return;
        };
        let publisher = self.update_publisher();
        for workspace in workspaces
            .into_iter()
            .filter(|ws| ws.project_id.as_ref() == Some(&id))
        {
            publisher
                .publish_agent_status(&workspace.workspace_id)
                .await;
        }
    }

    pub(crate) async fn handle_project_rename(
        &self,
        ctx: &SessionContext,
        request: ProjectRenameRequest,
    ) {
        let _guard = self.inner.operation_lock.lock().await;
        let result = self
            .edit_project(&request.project_id, move |_, project| {
                project.custom_name = request
                    .custom_name
                    .0
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                Ok(())
            })
            .await;
        ctx.send_session(SessionOutboundMessage::ProjectRenameResponse {
            payload: Box::new(ProjectRenameResponsePayload {
                request_id: request.request_id,
                project_id: request.project_id,
                accepted: result.is_ok(),
                custom_name: result
                    .as_ref()
                    .ok()
                    .and_then(|p| p.project_custom_name.as_value().cloned())
                    .into(),
                error: result.as_ref().err().cloned().into(),
            }),
        })
        .await;
        if let Ok(project) = result {
            self.project_changed(project).await;
        }
    }

    pub(crate) async fn handle_project_icon_set(
        &self,
        ctx: &SessionContext,
        request: ProjectIconSetRequest,
    ) {
        let _guard = self.inner.operation_lock.lock().await;
        let result = self
            .edit_project(&request.project_id, move |home, project| {
                project.custom_icon_revision = match request.source {
                    ProjectIconSource::Automatic => {
                        icon::delete(home, &project.project_id)?;
                        None
                    }
                    ProjectIconSource::Upload { data } => {
                        icon::save(home, &project.project_id, &data)?;
                        Some(uuid::Uuid::new_v4().to_string())
                    }
                };
                Ok(())
            })
            .await;
        ctx.send_session(SessionOutboundMessage::ProjectIconSetResponse {
            payload: Box::new(ProjectIconSetResponsePayload {
                request_id: request.request_id,
                project_id: request.project_id,
                accepted: result.is_ok(),
                error: result.as_ref().err().cloned().into(),
            }),
        })
        .await;
        if let Ok(project) = result {
            self.project_changed(project).await;
        }
    }

    async fn read_icon(&self, lookup: IconLookup) -> Result<Option<ProjectIcon>, String> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || match lookup {
            IconLookup::Id(id) => {
                let project = active_project(&inner, &id)?;
                Ok(icon::resolve(&inner.paseo_home, &project).map(|(_, icon)| icon))
            }
            IconLookup::Cwd(cwd) if cwd.is_empty() => Err("cwd is required".to_owned()),
            IconLookup::Cwd(cwd) => Ok(icon::discover(&inner.paseo_home, Path::new(&cwd))),
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(crate) async fn handle_project_icon_get(
        &self,
        ctx: &SessionContext,
        request: ProjectIconGetRequest,
    ) {
        let result = self
            .read_icon(IconLookup::Id(request.project_id.clone()))
            .await;
        ctx.send_session(SessionOutboundMessage::ProjectIconGetResponse {
            payload: Box::new(ProjectIconGetResponsePayload {
                request_id: request.request_id,
                project_id: request.project_id,
                error: result.as_ref().err().cloned().into(),
                icon: result.ok().flatten().into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_icon(
        &self,
        ctx: &SessionContext,
        request: ProjectIconRequest,
    ) {
        let cwd = request.cwd.trim().to_owned();
        let result = self.read_icon(IconLookup::Cwd(cwd.clone())).await;
        ctx.send_session(SessionOutboundMessage::ProjectIconResponse {
            payload: Box::new(ProjectIconResponsePayload {
                request_id: request.request_id,
                cwd,
                error: result.as_ref().err().cloned().into(),
                icon: result.ok().flatten().into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_remove(
        &self,
        services: &DaemonServices,
        ctx: &SessionContext,
        request: ProjectRemoveRequest,
    ) {
        let project_id = request.project_id;
        let removal = if ctx.delivery_capabilities().workspace_archive_warnings {
            let force = request.force == Some(true);
            self.remove_project(&services.agent, ctx.connection_id(), &project_id, force)
                .await
        } else {
            // Such a client expects worktrees to stay on disk.
            match self.unregister_project(&services.agent, &project_id).await {
                Ok((removed, unregistered)) => ProjectRemoval {
                    removed,
                    unregistered,
                    ..Default::default()
                },
                Err(error) => ProjectRemoval {
                    error: Some(error),
                    ..Default::default()
                },
            }
        };
        if removal.error.is_none() {
            let home = services.paseo_home.clone();
            let id = project_id.clone();
            let _ = tokio::task::spawn_blocking(move || icon::delete(&home, &id)).await;
            if removal.unregistered {
                publish_project(&self.inner, &project_id, None).await;
            }
        }
        ctx.send_session(SessionOutboundMessage::ProjectRemoveResponse {
            payload: Box::new(ProjectRemoveResponsePayload {
                request_id: request.request_id,
                project_id,
                accepted: removal.error.is_none(),
                error: removal.error.into(),
                removed_workspace_ids: removal.removed,
                blocked: removal.blocked,
            }),
        })
        .await;
    }
}

enum IconLookup {
    Id(String),
    Cwd(String),
}
