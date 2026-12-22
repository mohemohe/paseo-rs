//! The Add project dialog uses the events connection, including for registration-only actions.
use std::collections::BTreeSet;

use paseo_protocol::{
    DirectorySuggestionKind, GithubSearchResult, ProjectGithubCloneProtocol, ProjectSuggestion,
    SessionInboundMessage, SessionOutboundMessage, TrimmedNonEmptyString,
    WorkspaceProjectDescriptor,
};

use crate::i18n::{Lang, tr};

/// Hosts without project.add still need a directory workspace to register a project.
pub fn supports_project_add(features: &BTreeSet<String>) -> bool {
    features.contains("projectAdd")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddProjectAction {
    Add(String),
    Recent,
    Directories(String),
    Create {
        parent_path: String,
        name: String,
    },
    Search(String),
    Clone {
        repo: String,
        target_directory: String,
    },
}

impl AddProjectAction {
    pub(crate) fn request(self, id: &str) -> Result<SessionInboundMessage, String> {
        Ok(match self {
            Self::Add(path) => paseo_client::project_add_request(id, &path),
            Self::Recent => paseo_client::project_suggestions_request(id, None, None, None),
            Self::Directories(query) => paseo_client::directory_suggestions_request(
                id,
                &query,
                None,
                Some(false),
                Some(true),
                None,
                Some(30),
            ),
            Self::Create { parent_path, name } => {
                paseo_client::project_create_directory_request(id, &parent_path, &name)
            }
            Self::Search(query) => {
                paseo_client::workspace_github_search_repositories_request(id, &query, Some(30))
            }
            Self::Clone {
                repo,
                target_directory,
            } => {
                if repo.trim().encode_utf16().count() < 3 {
                    return Err("所有者名/リポジトリ名を入力してください".into());
                }
                paseo_client::project_github_clone_request(
                    id,
                    &repo,
                    (!repo.contains(':') && repo.matches('/').count() == 1)
                        .then_some(ProjectGithubCloneProtocol::Https),
                    TrimmedNonEmptyString::new(target_directory)?,
                )
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AddProjectResult {
    Added(crate::sidebar_model::ProjectInfo),
    Recent(Vec<ProjectSuggestion>),
    Directories(Vec<String>),
    Repositories(Vec<(String, String)>),
}

impl AddProjectResult {
    pub(crate) fn response_id(message: &SessionOutboundMessage) -> Option<&str> {
        use SessionOutboundMessage::*;
        Some(match message {
            ProjectAddResponse { payload } => &payload.request_id,
            ProjectCreateDirectoryResponse { payload } => &payload.request_id,
            ProjectGithubCloneResponse { payload } => &payload.request_id,
            ProjectSuggestionsResponse { payload } => &payload.request_id,
            DirectorySuggestionsResponse { payload } => &payload.request_id,
            WorkspaceGithubSearchRepositoriesResponse { payload } => &payload.request_id,
            _ => return None,
        })
    }

    pub(crate) fn response(
        message: &SessionOutboundMessage,
        register: impl FnOnce(&WorkspaceProjectDescriptor),
        lang: Lang,
    ) -> Result<Self, String> {
        use SessionOutboundMessage::*;
        let (project, error) = match message {
            ProjectAddResponse { payload } => (&payload.project, &payload.error),
            ProjectCreateDirectoryResponse { payload } => (&payload.project, &payload.error),
            ProjectGithubCloneResponse { payload } => (&payload.project, &payload.error),
            ProjectSuggestionsResponse { payload } => {
                if payload.suggestions.is_empty()
                    && let Some(error) = payload.provider_errors.first()
                {
                    return Err(error.message.clone());
                }
                return Ok(Self::Recent(payload.suggestions.clone()));
            }
            DirectorySuggestionsResponse { payload } => {
                if let Some(error) = payload.error.as_option() {
                    return Err(error.clone());
                }
                let paths = if payload.entries.is_empty() {
                    payload.directories.clone()
                } else {
                    payload
                        .entries
                        .iter()
                        .filter(|entry| entry.kind == DirectorySuggestionKind::Directory)
                        .map(|entry| entry.path.clone())
                        .collect()
                };
                return Ok(Self::Directories(paths));
            }
            WorkspaceGithubSearchRepositoriesResponse { payload } => {
                return match &payload.result {
                    GithubSearchResult::Success { .. } => Ok(Self::Repositories(
                        payload
                            .repositories
                            .iter()
                            .map(|repo| (repo.name_with_owner.clone(), repo.clone_url.clone()))
                            .collect(),
                    )),
                    GithubSearchResult::Error { error, .. }
                    | GithubSearchResult::Unavailable { error, .. }
                    | GithubSearchResult::Unauthenticated { error, .. } => Err(error.clone()),
                };
            }
            _ => return Err(tr(lang, "プロジェクト追加への応答が不正です").into()),
        };
        if let Some(error) = error.as_option() {
            return Err(error.clone());
        }
        let project = project
            .as_option()
            .ok_or_else(|| tr(lang, "プロジェクトを追加できませんでした"))?;
        register(project);
        Ok(Self::Added(crate::sidebar_model::ProjectInfo {
            id: project.project_id.clone(),
            name: crate::bridge_sidebar::custom_or(
                &project.project_custom_name,
                &project.project_display_name,
            ),
            root_path: project.project_root_path.clone(),
            view_key: String::new(),
            non_git: project.project_kind != paseo_protocol::ProjectKind::Git,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_project_requires_the_registration_feature() {
        assert!(!supports_project_add(&BTreeSet::new()));
        assert!(!supports_project_add(&BTreeSet::from([
            "projectSuggestions".into()
        ])));
        assert!(supports_project_add(&BTreeSet::from(["projectAdd".into()])));
    }

    #[test]
    fn add_project_github_search_failure_reaches_its_own_reply() {
        use crate::bridge::ProjectReply;
        use crate::bridge_sidebar::SidebarRequests;
        use paseo_protocol::{WireBool, WorkspaceGithubSearchRepositoriesResponsePayload};

        let mut sidebar = SidebarRequests::default();
        let (reply, result) = ProjectReply::channel();
        let Some(SessionInboundMessage::WorkspaceGithubSearchRepositories(request)) =
            sidebar.add_project_request(AddProjectAction::Search("paseo".into()), reply)
        else {
            panic!("missing repository search");
        };
        assert_eq!(request.query, "paseo");
        assert_eq!(request.limit, Some(30));
        let message = SessionOutboundMessage::WorkspaceGithubSearchRepositoriesResponse {
            payload: Box::new(WorkspaceGithubSearchRepositoriesResponsePayload {
                request_id: request.request_id,
                repositories: Vec::new(),
                result: GithubSearchResult::Unauthenticated {
                    available: WireBool,
                    error: "Sign in to GitHub".into(),
                },
            }),
        };
        assert!(sidebar.finish_add_project(&message, |_| panic!("search registered a project")));
        assert_eq!(result.try_recv().unwrap(), Err("Sign in to GitHub".into()));
    }

    #[test]
    fn add_project_github_clone_uses_the_selected_parent() {
        let action = AddProjectAction::Clone {
            repo: "owner/repo".into(),
            target_directory: "/projects".into(),
        };
        let SessionInboundMessage::ProjectGithubClone(request) = action.request("clone").unwrap()
        else {
            panic!("missing clone request");
        };
        assert_eq!(request.repo, "owner/repo");
        assert_eq!(
            request.clone_protocol,
            Some(ProjectGithubCloneProtocol::Https)
        );
        assert_eq!(request.target_directory.as_str(), "/projects");
    }
}
