use super::{SessionContext, WorkspaceService, describe::resolve_workspace_display_name};
use paseo_core::registry::{WorkspaceKind, WorkspaceRecord};
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceRecoveryInspectRequestPayload,
    WorkspaceRecoveryInspectResponsePayload, WorkspaceRecoveryRestoreRequestPayload,
    WorkspaceRecoveryRestoreResponsePayload, WorkspaceRecoveryState,
};
use std::path::Path;

pub(super) fn branch(record: &WorkspaceRecord) -> Option<&str> {
    match record.head.as_deref() {
        Some(head) => head.strip_prefix("refs/heads/"),
        None => record.branch.as_deref(),
    }
}

impl WorkspaceService {
    pub(super) async fn recovery_state(&self, id: &str) -> WorkspaceRecoveryState {
        let unavailable = |reason: &str, message: &str| WorkspaceRecoveryState::Unavailable {
            workspace_id: id.to_owned(),
            reason: reason.into(),
            message: message.into(),
        };
        let Ok(record) = self.record(id, true).await else {
            return unavailable(
                "workspace_not_found",
                "This workspace is no longer known to the host.",
            );
        };
        if record.archived_at.as_option().is_none() {
            return unavailable(
                "workspace_not_archived",
                "This workspace is not archived, but it is unavailable from the host.",
            );
        }
        let projects = self.inner.projects.clone();
        let project_id = record.project_id.clone();
        let cwd = record.cwd.clone();
        let source = record.main_repo_root.clone();
        let Ok(Some((existing, has_source))) = tokio::task::spawn_blocking(move || {
            let project = projects.get(&project_id).ok()??;
            let existing = Path::new(&cwd).is_dir();
            Some((
                existing,
                existing || Path::new(source.as_deref().unwrap_or(&project.root_path)).is_dir(),
            ))
        })
        .await
        else {
            return unavailable(
                "project_not_found",
                "The project for this archived workspace no longer exists.",
            );
        };
        let action = if existing {
            "unarchive"
        } else {
            if record.kind != WorkspaceKind::Worktree {
                return unavailable(
                    "workspace_directory_missing",
                    "The archived workspace directory no longer exists and cannot be recreated.",
                );
            }
            if !has_source {
                return unavailable(
                    "project_directory_missing",
                    "The source repository needed to restore this worktree no longer exists.",
                );
            }
            "restore"
        };
        WorkspaceRecoveryState::Recoverable {
            workspace_id: id.to_owned(),
            workspace_name: resolve_workspace_display_name(&record),
            action: action.into(),
            branch: branch(&record).map(str::to_owned).into(),
        }
    }

    pub(crate) async fn handle_workspace_recovery_inspect(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryInspectRequestPayload,
    ) {
        self.inner
            .archives
            .wait_for_archive(&request.workspace_id)
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryInspectResponse {
            payload: Box::new(WorkspaceRecoveryInspectResponsePayload {
                request_id: request.request_id,
                state: self.recovery_state(&request.workspace_id).await,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_recovery_restore(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryRestoreRequestPayload,
    ) {
        let result = self
            .recover(ctx.connection_id(), request.workspace_id.clone())
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryRestoreResponse {
            payload: Box::new(WorkspaceRecoveryRestoreResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                accepted: result.is_ok(),
                error: result.err().into(),
            }),
        })
        .await;
    }
}
