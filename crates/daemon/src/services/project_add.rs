use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    GithubSearchResult, OpenProjectRequestPayload, OpenProjectResponsePayload, OptionalNullable,
    ProjectAddRequestPayload, ProjectAddResponsePayload, ProjectCreateDirectoryRequestPayload,
    ProjectCreateDirectoryResponsePayload, ProjectGithubCloneRequestPayload,
    ProjectGithubCloneResponsePayload, ProjectProviderError, ProjectSuggestionsRequestPayload,
    ProjectSuggestionsResponsePayload, SessionOutboundMessage, WireBool,
    WorkspaceGithubSearchRepositoriesRequestPayload,
    WorkspaceGithubSearchRepositoriesResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_project_suggestions(
        &self,
        ctx: &SessionContext,
        request: ProjectSuggestionsRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ProjectSuggestionsResponse {
            payload: Box::new(ProjectSuggestionsResponsePayload {
                request_id: request.request_id,
                suggestions: vec![],
                provider_errors: vec![ProjectProviderError {
                    provider: "daemon".into(),
                    message: "not implemented".into(),
                }],
            }),
        })
        .await;
    }

    pub(crate) async fn handle_open_project(
        &self,
        ctx: &SessionContext,
        request: OpenProjectRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::OpenProjectResponse {
            payload: Box::new(OpenProjectResponsePayload {
                request_id: request.request_id,
                workspace: None.into(),
                error_code: OptionalNullable::Null,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_add(
        &self,
        ctx: &SessionContext,
        request: ProjectAddRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ProjectAddResponse {
            payload: Box::new(ProjectAddResponsePayload {
                request_id: request.request_id,
                project: None.into(),
                error_code: OptionalNullable::Null,
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_create_directory(
        &self,
        ctx: &SessionContext,
        request: ProjectCreateDirectoryRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ProjectCreateDirectoryResponse {
            payload: Box::new(ProjectCreateDirectoryResponsePayload {
                request_id: request.request_id,
                directory_path: None.into(),
                project: None.into(),
                error_code: None.into(),
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_github_search_repositories(
        &self,
        ctx: &SessionContext,
        request: WorkspaceGithubSearchRepositoriesRequestPayload,
    ) {
        ctx.send_session(
            SessionOutboundMessage::WorkspaceGithubSearchRepositoriesResponse {
                payload: Box::new(WorkspaceGithubSearchRepositoriesResponsePayload {
                    request_id: request.request_id,
                    repositories: vec![],
                    result: GithubSearchResult::Error {
                        available: WireBool,
                        error: "not implemented".into(),
                    },
                }),
            },
        )
        .await;
    }

    pub(crate) async fn handle_project_github_clone(
        &self,
        ctx: &SessionContext,
        request: ProjectGithubCloneRequestPayload,
    ) {
        ctx.send_session(SessionOutboundMessage::ProjectGithubCloneResponse {
            payload: Box::new(ProjectGithubCloneResponsePayload {
                request_id: request.request_id,
                repo: request.repo,
                checkout_path: None.into(),
                project: None.into(),
                error: Some("not implemented".to_owned()).into(),
            }),
        })
        .await;
    }
}
