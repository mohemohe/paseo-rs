//! Composer autocomplete payloads from Paseo v0.20.3.
use crate::{ProviderDraftConfig, RequiredNullable, json::deserialize_optional_nonnull as opt};
use serde::{Deserialize, Deserializer, Serialize};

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

pub use crate::session::{
    DirectorySuggestionEntry, DirectorySuggestionKind,
    DirectorySuggestionMatchMode as DirectoryMatchMode,
    DirectorySuggestionsRequestPayload as DirectorySuggestionsRequest,
    DirectorySuggestionsResponsePayload as DirectorySuggestionsResponse,
};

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
