use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    BranchSuggestionsRequestPayload, BranchSuggestionsResponsePayload,
    DirectorySuggestionsRequestPayload, DirectorySuggestionsResponsePayload,
    SessionOutboundMessage, ValidateBranchRequestPayload, ValidateBranchResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_validate_branch(
        &self,
        ctx: &SessionContext,
        request: ValidateBranchRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ValidateBranchResponse {
            payload: Box::new(ValidateBranchResponsePayload {
                request_id: request.request_id,
                exists: false,
                resolved_ref: None.into(),
                is_remote: false,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_branch_suggestions(
        &self,
        ctx: &SessionContext,
        request: BranchSuggestionsRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::BranchSuggestionsResponse {
            payload: Box::new(BranchSuggestionsResponsePayload {
                request_id: request.request_id,
                branches: vec![],
                branch_details: None,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_directory_suggestions(
        &self,
        ctx: &SessionContext,
        request: DirectorySuggestionsRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::DirectorySuggestionsResponse {
            payload: Box::new(DirectorySuggestionsResponsePayload {
                request_id: request.request_id,
                directories: vec![],
                entries: vec![],
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }
}
