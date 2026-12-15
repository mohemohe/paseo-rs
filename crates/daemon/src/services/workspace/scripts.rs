use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    OptionalNullable, SessionOutboundMessage, StartWorkspaceScriptRequestPayload,
    StartWorkspaceScriptResponsePayload, WorkspaceScriptListRequestPayload,
    WorkspaceScriptListResponsePayload, WorkspaceScriptStartRequestPayload,
    WorkspaceScriptStartResponsePayload, WorkspaceScriptStopRequestPayload,
    WorkspaceScriptStopResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_workspace_script_list(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptListRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptListResponse {
            payload: Box::new(WorkspaceScriptListResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: None,
                script: OptionalNullable::Missing,
                scripts: None,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_script_start(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptStartRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptStartResponse {
            payload: Box::new(WorkspaceScriptStartResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: Some(request.script_name),
                script: OptionalNullable::Missing,
                scripts: None,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_script_stop(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptStopRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptStopResponse {
            payload: Box::new(WorkspaceScriptStopResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: Some(request.script_name),
                script: OptionalNullable::Missing,
                scripts: None,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_start_workspace_script(
        &self,
        ctx: &SessionContext,
        request: StartWorkspaceScriptRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::StartWorkspaceScriptResponse {
            payload: Box::new(StartWorkspaceScriptResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: request.script_name,
                terminal_id: None.into(),
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }
}
