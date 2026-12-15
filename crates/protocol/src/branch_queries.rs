use crate::{PageLimit, RequiredNullable, json::deserialize_optional_nonnull as opt};
use serde::{Deserialize, Serialize};

wire_literal!(BranchRefMode, "exact");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryMatchMode {
    Fuzzy,
    Suffix,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DirectorySuggestionKind {
    File,
    Directory,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestion {
    pub path: String,
    pub kind: DirectorySuggestionKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BranchDetail {
    pub name: String,
    pub committer_date: serde_json::Number,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub has_local: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub has_remote: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_ahead: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_behind: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ValidateBranchRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub branch_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ValidateBranchResponsePayload {
    pub request_id: String,
    pub exists: bool,
    pub resolved_ref: RequiredNullable<String>,
    pub is_remote: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BranchSuggestionsRequestPayload {
    pub request_id: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub query: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<PageLimit>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ref_mode: Option<BranchRefMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BranchSuggestionsResponsePayload {
    pub request_id: String,
    pub branches: Vec<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch_details: Option<Vec<BranchDetail>>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsRequestPayload {
    pub request_id: String,
    pub query: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_files: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_directories: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub match_mode: Option<DirectoryMatchMode>,
    #[serde(
        default,
        deserialize_with = "suggestion_limit::<100, _>",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsResponsePayload {
    pub request_id: String,
    pub directories: Vec<String>,
    #[serde(default)]
    pub entries: Vec<DirectorySuggestion>,
    pub error: RequiredNullable<String>,
}

pub(crate) fn suggestion_limit<'de, const MAX: u32, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<u32>, D::Error> {
    let limit = u32::deserialize(d)?;
    if (1..=MAX).contains(&limit) {
        Ok(Some(limit))
    } else {
        Err(serde::de::Error::custom(format!(
            "expected limit in 1..={MAX}"
        )))
    }
}
