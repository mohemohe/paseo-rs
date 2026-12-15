use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    ProjectConfigError, ProjectConfigResult, ReadProjectConfigRequestPayload,
    ReadProjectConfigResponsePayload, SessionOutboundMessage, WireBool,
    WriteProjectConfigRequestPayload, WriteProjectConfigResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_read_project_config(
        &self,
        ctx: &SessionContext,
        request: ReadProjectConfigRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ReadProjectConfigResponse {
            payload: Box::new(ReadProjectConfigResponsePayload {
                request_id: request.request_id,
                repo_root: request.repo_root,
                result: ProjectConfigResult::Failure {
                    ok: WireBool,
                    error: ProjectConfigError::WriteFailed,
                },
            }),
        })
        .await;
    }

    pub(crate) async fn handle_write_project_config(
        &self,
        ctx: &SessionContext,
        request: WriteProjectConfigRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::WriteProjectConfigResponse {
            payload: Box::new(WriteProjectConfigResponsePayload {
                request_id: request.request_id,
                repo_root: request.repo_root,
                result: ProjectConfigResult::Failure {
                    ok: WireBool,
                    error: ProjectConfigError::WriteFailed,
                },
            }),
        })
        .await;
    }
}
