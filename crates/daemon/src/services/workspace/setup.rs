use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceSetupRunRequestPayload, WorkspaceSetupRunResponsePayload,
    WorkspaceSetupStatusRequestPayload, WorkspaceSetupStatusResponsePayload,
    WorkspaceSetupSubscribeRequestPayload, WorkspaceSetupSubscribeResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_workspace_setup_status(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupStatusRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceSetupStatusResponse {
            payload: Box::new(WorkspaceSetupStatusResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                snapshot: None.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_setup_subscribe(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupSubscribeRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceSetupSubscribeResponse {
            payload: Box::new(WorkspaceSetupSubscribeResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                subscription_id: None,
                snapshot: None.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_setup_run(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupRunRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceSetupRunResponse {
            payload: Box::new(WorkspaceSetupRunResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                started: false,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }
}
