use crate::{
    NonEmptyString, OptionalNullable, RequiredNullable, TrimmedNonEmptyString, WireBool,
    WorkspaceDescriptor, WorkspaceProjectDescriptor, json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSuggestion {
    pub root_path: String,
    pub display_name: String,
    pub session_count: u64,
    pub provider_ids: Vec<String>,
    pub last_activity_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectProviderError {
    pub provider: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GithubRepositoryVisibility {
    Public,
    Private,
    Internal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectGithubCloneProtocol {
    Https,
    Ssh,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GithubRepository {
    pub id: NonEmptyString,
    pub name: NonEmptyString,
    #[serde(deserialize_with = "repository_field")]
    pub name_with_owner: String,
    pub description: RequiredNullable<String>,
    pub visibility: GithubRepositoryVisibility,
    pub updated_at: String,
    #[serde(deserialize_with = "repository_field")]
    pub clone_url: String,
}

fn repository_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let repo = String::deserialize(d)?;
    let repo = repo.trim();
    if repo.encode_utf16().count() < 3 {
        return Err(serde::de::Error::custom("expected owner/repository"));
    }
    Ok(repo.to_owned())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GithubSearchResult {
    Success {
        available: WireBool<true>,
        error: (),
    },
    Unavailable {
        available: WireBool<false>,
        reason: GhMissing,
        error: String,
    },
    Unauthenticated {
        available: WireBool<false>,
        error: String,
    },
    Error {
        available: WireBool<true>,
        error: String,
    },
}
wire_literal!(GhMissing, "gh_missing");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSuggestionsRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub providers: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub since: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::branch_queries::suggestion_limit::<100, _>",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSuggestionsResponsePayload {
    pub request_id: String,
    pub suggestions: Vec<ProjectSuggestion>,
    pub provider_errors: Vec<ProjectProviderError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenProjectRequestPayload {
    pub request_id: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenProjectResponsePayload {
    pub request_id: String,
    pub workspace: RequiredNullable<WorkspaceDescriptor>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "directory_error_code",
        skip_serializing_if = "OptionalNullable::is_missing"
    )]
    pub error_code: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAddRequestPayload {
    pub request_id: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAddResponsePayload {
    pub request_id: String,
    pub project: RequiredNullable<WorkspaceProjectDescriptor>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "directory_error_code",
        skip_serializing_if = "OptionalNullable::is_missing"
    )]
    pub error_code: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCreateDirectoryRequestPayload {
    pub request_id: String,
    pub parent_path: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCreateDirectoryResponsePayload {
    pub request_id: String,
    pub directory_path: RequiredNullable<String>,
    pub project: RequiredNullable<WorkspaceProjectDescriptor>,
    pub error: RequiredNullable<String>,
    pub error_code: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGithubSearchRepositoriesRequestPayload {
    pub request_id: String,
    pub query: String,
    #[serde(
        default,
        deserialize_with = "crate::branch_queries::suggestion_limit::<50, _>",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGithubSearchRepositoriesResponsePayload {
    pub request_id: String,
    pub repositories: Vec<GithubRepository>,
    #[serde(flatten)]
    pub result: GithubSearchResult,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectGithubCloneRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "repository_path")]
    pub repo: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub clone_protocol: Option<ProjectGithubCloneProtocol>,
    pub target_directory: TrimmedNonEmptyString,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectGithubCloneResponsePayload {
    pub request_id: String,
    #[serde(deserialize_with = "repository_path")]
    pub repo: String,
    pub checkout_path: RequiredNullable<String>,
    pub project: RequiredNullable<WorkspaceProjectDescriptor>,
    pub error: RequiredNullable<String>,
}

// Newer codes on open/add degrade to null. Create-directory codes are open-ended.
fn directory_error_code<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<OptionalNullable<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(code) if code == "directory_not_found" => {
            OptionalNullable::Value(code)
        }
        _ => OptionalNullable::Null,
    })
}

fn repository_field<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if value.encode_utf16().count() < 3 {
        return Err(serde::de::Error::custom(
            "expected at least three characters",
        ));
    }
    Ok(value)
}
