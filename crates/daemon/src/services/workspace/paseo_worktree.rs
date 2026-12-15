use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    CheckoutError, CheckoutErrorCode, CreatePaseoWorktreeRequestPayload,
    CreatePaseoWorktreeResponsePayload, PaseoWorktreeArchiveRequestPayload,
    PaseoWorktreeArchiveResponsePayload, PaseoWorktreeListRequestPayload,
    PaseoWorktreeListResponsePayload, SessionOutboundMessage,
};
impl WorkspaceService {
    pub(crate) async fn handle_paseo_worktree_list(
        &self,
        ctx: &SessionContext,
        request: PaseoWorktreeListRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::PaseoWorktreeListResponse {
            payload: Box::new(PaseoWorktreeListResponsePayload {
                request_id: request.request_id,
                worktrees: vec![],
                error: Some(CheckoutError {
                    code: CheckoutErrorCode::Unknown,
                    message: "not implemented".into(),
                })
                .into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_create_paseo_worktree(
        &self,
        ctx: &SessionContext,
        request: CreatePaseoWorktreeRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::CreatePaseoWorktreeResponse {
            payload: Box::new(CreatePaseoWorktreeResponsePayload {
                request_id: request.request_id,
                workspace: None.into(),
                error_code: None,
                setup_terminal_id: None.into(),
                setup_skipped_reason: None,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_paseo_worktree_archive(
        &self,
        ctx: &SessionContext,
        request: PaseoWorktreeArchiveRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::PaseoWorktreeArchiveResponse {
            payload: Box::new(PaseoWorktreeArchiveResponsePayload {
                request_id: request.request_id,
                success: false,
                removed_agents: None,
                removed_directory: None,
                directory_left_behind: None,
                error: Some(CheckoutError {
                    code: CheckoutErrorCode::Unknown,
                    message: "not implemented".into(),
                })
                .into(),
            }),
        })
        .await;
    }
}
