use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceRecoveryInspectRequestPayload,
    WorkspaceRecoveryInspectResponsePayload, WorkspaceRecoveryRestoreRequestPayload,
    WorkspaceRecoveryRestoreResponsePayload, WorkspaceRecoveryState,
};
impl WorkspaceService {
    pub(crate) async fn handle_workspace_recovery_inspect(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryInspectRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryInspectResponse {
            payload: Box::new(WorkspaceRecoveryInspectResponsePayload {
                request_id: request.request_id,
                state: WorkspaceRecoveryState::Unavailable {
                    workspace_id: request.workspace_id,
                    reason: "unavailable".into(),
                    message: "not implemented".into(),
                },
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_recovery_restore(
        &self,
        ctx: &SessionContext,
        request: WorkspaceRecoveryRestoreRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceRecoveryRestoreResponse {
            payload: Box::new(WorkspaceRecoveryRestoreResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                accepted: false,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }
}
