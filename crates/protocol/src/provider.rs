//! Provider catalogue, agent-config and file-upload wire types.
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `AgentModelDefinitionSchema`, `ProviderSnapshotEntrySchema`, the compact snapshot schemas
//! (`provider-snapshot-codec.ts`), `GetProvidersSnapshotRequestMessageSchema` /
//! `GetProvidersSnapshotResponseMessageSchema` / `ProvidersSnapshotUpdateMessageSchema`,
//! `ProviderControlsListRequestMessageSchema` / `ProviderControlsListResponseMessageSchema`,
//! `ListProviderModelsRequestMessageSchema` / `ListProviderModesRequestMessageSchema` and their
//! responses, `SetAgentModeRequestMessageSchema`, `SetAgentModelRequestMessageSchema`,
//! `SetAgentThinkingRequestMessageSchema`, `SetAgentFeatureRequestMessageSchema`,
//! `AgentConfigApplyRequestMessageSchema`, `FileUploadRequestSchema` and
//! `FileUploadResponseSchema`. The responses of the agent-config requests are the existing
//! [`crate::AgentActionAck`] payloads.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::agent::{
    AgentAttachment, AgentMode, AgentOptionControl, AgentSelectOption, ProviderOptions,
    UploadedFileRole,
};
use crate::json::{OptionalNullable, RequiredNullable};
use crate::validated::NonEmptyString;

fn opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    crate::json::deserialize_optional_nonnull(deserializer)
}

open_string_enum! {
    /// `ProviderStatusSchema`.
    pub enum ProviderStatus {
        Ready => "ready",
        Loading => "loading",
        Error => "error",
        Unavailable => "unavailable",
    }
}

/// `AgentModelDefinitionSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentModelDefinition {
    pub provider: String,
    pub id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub aliases: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_selectable: Option<bool>,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_default: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window_max_tokens: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_options: Option<Vec<AgentSelectOption>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy: Option<bool>,
}

/// `CompactProviderSnapshotModelSchema`: a model without `provider` and `thinkingOptions`,
/// whose thinking options and default live in the snapshot's `thinkingSets[thinkingSet]`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompactProviderSnapshotModel {
    pub id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub aliases: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_selectable: Option<bool>,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_default: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window_max_tokens: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_set: Option<u32>,
}

/// `ProviderSnapshotEntrySchema`, generic over the model row so the compact form
/// (`CompactProviderSnapshotEntrySchema`) shares every other field.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    rename_all = "camelCase",
    bound(serialize = "M: Serialize", deserialize = "M: Deserialize<'de>")
)]
pub struct ProviderSnapshotEntry<M = AgentModelDefinition> {
    pub provider: String,
    pub status: ProviderStatus,
    /// Upstream defaults a missing value to `true`; see [`Self::is_enabled`].
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub models: Option<Vec<M>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub modes: Option<Vec<AgentMode>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fetched_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon_svg: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub docs_url: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub default_mode_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub launch_wrap: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub shown_models: Option<Vec<String>>,
    /// The account that the provider's models and agents need.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub authentication: Option<AuthenticationLink>,
    /// What this instance of the provider can be set to.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance_settings: Option<ProviderInstanceSettingsSnapshot>,
}

/// `ProviderInstanceSettingsSnapshotSchema`: a form for the settings, without any secret value.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstanceSettingsSnapshot {
    /// `ProviderConfigFieldSchema`. Later versions can have other types of fields.
    pub fields: Vec<Value>,
    /// The values that are not secret, by field.
    pub values: Map<String, Value>,
    /// Whether each `secret` field has a stored value.
    pub secret_status: BTreeMap<String, bool>,
}

/// `AuthenticationLinkSchema`: the source that signs in to an account.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationLink {
    pub source_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub credential_type: Option<String>,
}

/// `CompactProviderSnapshotEntrySchema`.
pub type CompactProviderSnapshotEntry = ProviderSnapshotEntry<CompactProviderSnapshotModel>;

impl<M> ProviderSnapshotEntry<M> {
    /// `enabled`, with upstream's parse default (`true`) for a missing value.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    fn with_models<N>(self, models: Option<Vec<N>>) -> ProviderSnapshotEntry<N> {
        ProviderSnapshotEntry {
            provider: self.provider,
            status: self.status,
            enabled: self.enabled,
            source: self.source,
            error: self.error,
            models,
            modes: self.modes,
            fetched_at: self.fetched_at,
            label: self.label,
            description: self.description,
            icon_svg: self.icon_svg,
            docs_url: self.docs_url,
            default_mode_id: self.default_mode_id,
            launch_wrap: self.launch_wrap,
            shown_models: self.shown_models,
            authentication: self.authentication,
            instance_settings: self.instance_settings,
        }
    }
}

/// `ProviderSnapshotThinkingSetSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSnapshotThinkingSet {
    pub options: Vec<AgentSelectOption>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_option_id: Option<String>,
}

/// `CompactProviderSnapshotSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompactProviderSnapshot {
    pub entries: Vec<CompactProviderSnapshotEntry>,
    pub thinking_sets: Vec<ProviderSnapshotThinkingSet>,
}

impl CompactProviderSnapshot {
    /// Upstream `compactProviderSnapshot`: identical thinking sets are stored once.
    pub fn compact(entries: &[ProviderSnapshotEntry]) -> Self {
        let mut thinking_sets: Vec<ProviderSnapshotThinkingSet> = Vec::new();
        let mut indexes: HashMap<String, u32> = HashMap::new();
        let entries = entries
            .iter()
            .cloned()
            .map(|entry| {
                let models = entry.models.clone().map(|models| {
                    models
                        .into_iter()
                        .map(|model| compact_model(model, &mut thinking_sets, &mut indexes))
                        .collect()
                });
                entry.with_models(models)
            })
            .collect();
        Self {
            entries,
            thinking_sets,
        }
    }

    /// Upstream `expandProviderSnapshot`. Fails when a model names a missing thinking set.
    pub fn expand(&self) -> Result<Vec<ProviderSnapshotEntry>, String> {
        self.entries
            .iter()
            .cloned()
            .map(|entry| {
                let provider = entry.provider.clone();
                let models = match entry.models.clone() {
                    None => None,
                    Some(models) => Some(
                        models
                            .into_iter()
                            .map(|model| expand_model(&provider, model, &self.thinking_sets))
                            .collect::<Result<Vec<_>, _>>()?,
                    ),
                };
                Ok(entry.with_models(models))
            })
            .collect()
    }
}

fn compact_model(
    model: AgentModelDefinition,
    thinking_sets: &mut Vec<ProviderSnapshotThinkingSet>,
    indexes: &mut HashMap<String, u32>,
) -> CompactProviderSnapshotModel {
    let mut compact = CompactProviderSnapshotModel {
        id: model.id,
        aliases: model.aliases,
        is_selectable: model.is_selectable,
        label: model.label,
        description: model.description,
        is_default: model.is_default,
        metadata: model.metadata,
        context_window_max_tokens: model.context_window_max_tokens,
        default_thinking_option_id: None,
        legacy: model.legacy,
        thinking_set: None,
    };
    let Some(options) = model.thinking_options else {
        compact.default_thinking_option_id = model.default_thinking_option_id;
        return compact;
    };
    let set = ProviderSnapshotThinkingSet {
        options,
        default_option_id: model.default_thinking_option_id,
    };
    let key = serde_json::to_string(&set).unwrap_or_default();
    let index = match indexes.get(&key) {
        Some(index) => *index,
        None => {
            let index = u32::try_from(thinking_sets.len()).unwrap_or(u32::MAX);
            thinking_sets.push(set);
            indexes.insert(key, index);
            index
        }
    };
    compact.thinking_set = Some(index);
    compact
}

fn expand_model(
    provider: &str,
    model: CompactProviderSnapshotModel,
    thinking_sets: &[ProviderSnapshotThinkingSet],
) -> Result<AgentModelDefinition, String> {
    let mut expanded = AgentModelDefinition {
        provider: provider.to_owned(),
        id: model.id,
        aliases: model.aliases,
        is_selectable: model.is_selectable,
        label: model.label,
        description: model.description,
        is_default: model.is_default,
        metadata: model.metadata,
        context_window_max_tokens: model.context_window_max_tokens,
        thinking_options: None,
        default_thinking_option_id: model.default_thinking_option_id,
        legacy: model.legacy,
    };
    if let Some(index) = model.thinking_set {
        let set = thinking_sets
            .get(index as usize)
            .ok_or_else(|| format!("Provider snapshot references missing thinking set {index}"))?;
        expanded.thinking_options = Some(set.options.clone());
        if set.default_option_id.is_some() {
            expanded.default_thinking_option_id = set.default_option_id.clone();
        }
    }
    Ok(expanded)
}

/// `get_providers_snapshot_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetProvidersSnapshotRequestPayload {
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
    pub if_none_match: Option<String>,
    pub request_id: String,
}

/// `get_providers_snapshot_response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetProvidersSnapshotResponsePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    pub entries: Vec<ProviderSnapshotEntry>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub compact_snapshot: Option<CompactProviderSnapshot>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fetched_at: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub not_modified: Option<bool>,
    pub generated_at: String,
    pub request_id: String,
}

impl GetProvidersSnapshotResponsePayload {
    /// The full entries: the expanded compact snapshot when the daemon sent one (it then sends
    /// `entries: []`), else `entries`.
    pub fn resolved_entries(&self) -> Result<Vec<ProviderSnapshotEntry>, String> {
        match &self.compact_snapshot {
            Some(compact) => compact.expand(),
            None => Ok(self.entries.clone()),
        }
    }
}

/// `providers_snapshot_update` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProvidersSnapshotUpdatePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    pub entries: Vec<ProviderSnapshotEntry>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub compact_snapshot: Option<CompactProviderSnapshot>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fetched_at: Option<BTreeMap<String, String>>,
    pub generated_at: String,
}

/// `ListCommandsDraftConfigSchema`: the composer's draft agent config.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDraftConfig {
    pub provider: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub feature_values: Option<ProviderOptions>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_options: Option<ProviderOptions>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAvailability {
    pub provider: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderFeaturesRequestPayload {
    pub request_id: String,
    pub draft_config: ProviderDraftConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderFeaturesResponsePayload {
    pub request_id: String,
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub features: Option<Vec<crate::AgentFeature>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
    pub fetched_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListAvailableProvidersRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListAvailableProvidersResponsePayload {
    pub request_id: String,
    pub providers: Vec<ProviderAvailability>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
    pub fetched_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshProvidersSnapshotRequestPayload {
    pub request_id: String,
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
    pub providers: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshProvidersSnapshotResponsePayload {
    pub request_id: String,
    pub acknowledged: bool,
}

/// `provider.controls.list.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderControlsListRequestPayload {
    pub draft_config: ProviderDraftConfig,
    pub request_id: String,
}

/// `provider.controls.list.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderControlsListResponsePayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub controls: Option<Vec<AgentOptionControl>>,
    /// Effective options for the draft: config defaults merged with the draft's own.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<ProviderOptions>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
    pub fetched_at: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderInstallationInspection {
    Installed {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        version: Option<String>,
    },
    NotInstalled,
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallation {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub install_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub update_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub inspection: Option<ProviderInstallationInspection>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub can_update: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderInstallationUpdateCheck {
    Current,
    Available {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        versions: Option<Vec<String>>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        message: Option<String>,
    },
    Unknown {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        message: Option<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderInstallationUpdateOutputType {
    Stdout,
    Stderr,
    Message,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateOutput {
    pub r#type: ProviderInstallationUpdateOutputType,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProviderInstallationUpdateOperation {
    Running {
        id: String,
        started_at: String,
    },
    Succeeded {
        id: String,
        started_at: String,
        finished_at: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        message: Option<String>,
    },
    Failed {
        id: String,
        started_at: String,
        finished_at: String,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdate {
    pub operation: ProviderInstallationUpdateOperation,
    pub output: Vec<ProviderInstallationUpdateOutput>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub truncated: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDiagnosticRequestPayload {
    pub provider: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDiagnosticResponsePayload {
    pub provider: String,
    pub request_id: String,
    pub diagnostic: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationInspectRequestPayload {
    pub provider: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationInspectResponsePayload {
    pub provider: String,
    pub request_id: String,
    pub installation: RequiredNullable<ProviderInstallation>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationCheckUpdatesRequestPayload {
    pub provider: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationCheckUpdatesResponsePayload {
    pub provider: String,
    pub request_id: String,
    pub update_check: RequiredNullable<ProviderInstallationUpdateCheck>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstanceSecretsSetRequestPayload {
    /// The ID of the instance.
    pub provider: String,
    /// A string stores the secret of that field, null clears it, and others stay as they are.
    pub secrets: BTreeMap<String, Option<String>>,
    pub request_id: String,
}

impl std::fmt::Debug for ProviderInstanceSecretsSetRequestPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderInstanceSecretsSetRequestPayload")
            .field("provider", &self.provider)
            .field("secrets", &self.secrets.keys())
            .field("request_id", &self.request_id)
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstanceSecretsSetResponsePayload {
    pub provider: String,
    /// Whether each secret field has a stored value. Null when `error` is set.
    pub secret_status: RequiredNullable<BTreeMap<String, bool>>,
    pub error: RequiredNullable<String>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateRequestPayload {
    pub provider: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateResponsePayload {
    pub provider: String,
    pub request_id: String,
    pub update: RequiredNullable<ProviderInstallationUpdate>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateSubscribeRequestPayload {
    pub provider: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateSubscribeResponsePayload {
    pub provider: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub update: RequiredNullable<ProviderInstallationUpdate>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateProgressPayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub operation: ProviderInstallationUpdateOperation,
    pub output: Vec<ProviderInstallationUpdateOutput>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationUpdateClearedPayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub operation_id: String,
}

/// `list_provider_models_request` and `list_provider_modes_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderCatalogRequestPayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    pub request_id: String,
}

/// `list_provider_models_response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderModelsResponsePayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub models: Option<Vec<AgentModelDefinition>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
    pub fetched_at: String,
    pub request_id: String,
}

/// `list_provider_modes_response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderModesResponsePayload {
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub modes: Option<Vec<AgentMode>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
    pub fetched_at: String,
    pub request_id: String,
}

/// `set_agent_mode_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentModeRequestPayload {
    pub agent_id: String,
    pub mode_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_provider: Option<String>,
    pub request_id: String,
}

/// `set_agent_model_request`. A null `modelId` selects the provider's default model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentModelRequestPayload {
    pub agent_id: String,
    pub model_id: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_provider: Option<String>,
    pub request_id: String,
}

/// `set_agent_thinking_request`. A null `thinkingOptionId` selects the model's default.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentThinkingRequestPayload {
    pub agent_id: String,
    pub thinking_option_id: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_provider: Option<String>,
    pub request_id: String,
}

/// `set_agent_feature_request` (COMPAT(featureValues)): a one-key options patch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentFeatureRequestPayload {
    pub agent_id: String,
    pub feature_id: String,
    /// `z.unknown()`: an omitted value reads as JSON null.
    #[serde(default)]
    pub value: Value,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_provider: Option<String>,
    pub request_id: String,
}

/// `AgentConfigApplySchema`: every field is optional and an omitted field is left alone;
/// `null` on model and thinking clears them. `options` patches top-level keys (`null` removes
/// a key); `featureValues` (COMPAT) folds into the same patch.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfigApply {
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub model_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub feature_values: Option<ProviderOptions>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<ProviderOptions>,
}

/// `agent.config.apply.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfigApplyRequestPayload {
    pub agent_id: String,
    pub config: AgentConfigApply,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_provider: Option<String>,
    pub request_id: String,
}

/// `file.upload.request`: announces the file whose bytes follow as `FileBegin`, `FileChunk`
/// and `FileEnd` binary frames carrying the same request id.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileUploadRequestPayload {
    pub file_name: NonEmptyString,
    pub mime_type: NonEmptyString,
    pub size: u64,
    pub modified_at: String,
    pub request_id: String,
}

wire_literal!(
    /// The `type` of an [`UploadedFileAttachment`].
    UploadedFileType,
    "uploaded_file"
);

/// `UploadedFileAttachmentSchema`: a file stored under the daemon's `uploads` directory.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UploadedFileAttachment {
    #[serde(rename = "type")]
    pub kind: UploadedFileType,
    pub id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<UploadedFileRole>,
}

impl UploadedFileAttachment {
    /// The same file as an `uploaded_file` [`AgentAttachment`].
    pub fn into_agent_attachment(self) -> AgentAttachment {
        AgentAttachment::UploadedFile {
            id: self.id,
            file_name: self.file_name,
            mime_type: self.mime_type,
            size: self.size,
            path: self.path,
            role: self.role,
        }
    }
}

/// `file.upload.response` payload: exactly one of `file` and `error` is non-null.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileUploadResponsePayload {
    pub request_id: String,
    pub file: RequiredNullable<UploadedFileAttachment>,
    pub error: RequiredNullable<String>,
}
