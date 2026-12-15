use crate::{RequiredNullable, json::deserialize_optional_nonnull as opt};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectConfigRevision {
    pub mtime_ms: serde_json::Number,
    pub size: serde_json::Number,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "code",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProjectConfigError {
    ProjectNotFound,
    InvalidProjectConfig,
    StaleProjectConfig {
        current_revision: RequiredNullable<ProjectConfigRevision>,
    },
    WriteFailed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum ProjectConfigResult<C, R> {
    Success {
        ok: WireBool<true>,
        config: C,
        revision: R,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        has_uncommitted_worktree_setup_changes: Option<bool>,
    },
    Failure {
        ok: WireBool<false>,
        error: ProjectConfigError,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReadProjectConfigRequestPayload {
    pub request_id: String,
    pub repo_root: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReadProjectConfigResponsePayload {
    pub request_id: String,
    pub repo_root: String,
    #[serde(flatten)]
    pub result: ProjectConfigResult<
        RequiredNullable<serde_json::Value>,
        RequiredNullable<ProjectConfigRevision>,
    >,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WriteProjectConfigRequestPayload {
    pub request_id: String,
    pub repo_root: String,
    pub config: serde_json::Value,
    pub expected_revision: RequiredNullable<ProjectConfigRevision>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WriteProjectConfigResponsePayload {
    pub request_id: String,
    pub repo_root: String,
    #[serde(flatten)]
    pub result: ProjectConfigResult<serde_json::Value, ProjectConfigRevision>,
}

/// Boolean literal discriminator used by upstream's config and GitHub unions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireBool<const VALUE: bool>;
impl<const VALUE: bool> Serialize for WireBool<VALUE> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bool(VALUE)
    }
}
impl<'de, const VALUE: bool> Deserialize<'de> for WireBool<VALUE> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if bool::deserialize(d)? == VALUE {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("unexpected boolean discriminator"))
        }
    }
}
