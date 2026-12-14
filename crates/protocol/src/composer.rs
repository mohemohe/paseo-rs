//! Composer autocomplete payloads from Paseo v0.20.3.
use crate::{ProviderDraftConfig, RequiredNullable, json::deserialize_optional_nonnull as opt};
use serde::{Deserialize, Deserializer, Serialize};

fn limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    let n = u8::deserialize(d)?;
    if (1..=100).contains(&n) {
        Ok(Some(n))
    } else {
        Err(serde::de::Error::custom("limit must be 1..=100"))
    }
}

fn kind<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SlashCommandKind>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(Some(
        serde_json::from_value(value).unwrap_or(SlashCommandKind::Command),
    ))
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SlashCommandKind {
    Command,
    Skill,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DirectoryMatchMode {
    Fuzzy,
    Suffix,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DirectorySuggestionKind {
    File,
    Directory,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsRequest {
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
        deserialize_with = "limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u8>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionEntry {
    pub path: String,
    pub kind: DirectorySuggestionKind,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsResponse {
    pub request_id: String,
    pub directories: Vec<String>,
    #[serde(default)]
    pub entries: Vec<DirectorySuggestionEntry>,
    pub error: RequiredNullable<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListCommandsRequest {
    pub request_id: String,
    pub agent_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub draft_config: Option<ProviderDraftConfig>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSlashCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: String,
    #[serde(
        default,
        deserialize_with = "kind",
        skip_serializing_if = "Option::is_none"
    )]
    pub kind: Option<SlashCommandKind>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListCommandsResponse {
    pub request_id: String,
    pub agent_id: String,
    pub commands: Vec<AgentSlashCommand>,
    pub error: RequiredNullable<String>,
}
