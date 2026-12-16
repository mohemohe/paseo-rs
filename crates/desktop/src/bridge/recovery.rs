//! History recovery runs on the control connection. The directory subscription
//! remains responsible for publishing the restored workspace.
use paseo_client::{
    DaemonClient, new_request_id, workspace_archive_list_request,
    workspace_recovery_inspect_request, workspace_recovery_restore_request,
};
use paseo_protocol::{
    ArchivedWorkspacePayload, PageLimit, SessionOutboundMessage,
    WorkspaceArchiveListRequestPayload, WorkspaceRecoveryState,
};

pub(super) async fn list(
    client: &mut DaemonClient,
    query: Option<String>,
    include_background: Option<bool>,
) -> Result<Vec<ArchivedWorkspacePayload>, String> {
    let id = new_request_id();
    let message = workspace_archive_list_request(WorkspaceArchiveListRequestPayload {
        request_id: id.clone(),
        limit: PageLimit::new(200)?,
        query,
        workspace_id: None,
        include_background,
    });
    match client.request(message, &id).await {
        Ok(SessionOutboundMessage::WorkspaceArchiveListResponse { payload }) => {
            Ok(payload.workspaces)
        }
        Ok(_) => Err("Unexpected workspace archive list response".into()),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) async fn recover(client: &mut DaemonClient, target: &str) -> Result<(), String> {
    let id = new_request_id();
    let message = workspace_recovery_inspect_request(&id, target);
    let state = match client.request(message, &id).await {
        Ok(SessionOutboundMessage::WorkspaceRecoveryInspectResponse { payload }) => payload.state,
        Ok(_) => return Err("Unexpected workspace inspection response".into()),
        Err(error) => return Err(error.to_string()),
    };
    match state {
        WorkspaceRecoveryState::Unavailable { message, .. } => return Err(message),
        WorkspaceRecoveryState::Recoverable { workspace_id, .. } if workspace_id == target => {}
        _ => return Err("Unexpected workspace in recovery inspection".into()),
    }
    let id = new_request_id();
    let message = workspace_recovery_restore_request(&id, target);
    match client.request(message, &id).await {
        Ok(SessionOutboundMessage::WorkspaceRecoveryRestoreResponse { payload })
            if payload.workspace_id == target =>
        {
            if payload.accepted {
                Ok(())
            } else {
                Err(payload
                    .error
                    .into_option()
                    .unwrap_or_else(|| "ワークスペースを復元できませんでした".into()))
            }
        }
        Ok(_) => Err("Unexpected workspace restore response".into()),
        Err(error) => Err(error.to_string()),
    }
}
