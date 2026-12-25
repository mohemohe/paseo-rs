use crate::atomic_file::write_json_file_atomic;
use crate::paths::{get_relative_path_inside_root, normalize_path_for_identity};
use crate::storage_json::{OptionalNullable, RequiredNullable, optional_nonnull};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

pub type AgentStorageLogger = Arc<dyn Fn(&str, &Path, &str) + Send + Sync>;
pub type JsonObject = Map<String, Value>;
pub type StringRecord = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Initializing,
    Idle,
    Running,
    Error,
    Closed,
}

fn default_closed() -> AgentStatus {
    AgentStatus::Closed
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    Finished,
    Error,
    Permission,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentMetricTone {
    Default,
    Ok,
    Warning,
    Danger,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMetric {
    pub label: String,
    pub value: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<AgentMetricTone>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPersistenceHandle {
    pub provider: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub native_handle: OptionalNullable<Value>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<JsonObject>,
}

impl AgentPersistenceHandle {
    pub fn new(provider: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            session_id: session_id.into(),
            native_handle: OptionalNullable::Missing,
            metadata: None,
        }
    }

    /// The native handle as text. Earlier versions wrapped a session file in an object.
    pub fn native_id(&self) -> Option<&str> {
        let native = self.native_handle.as_option()?;
        native.as_str().or_else(|| native["sessionFile"].as_str())
    }
}

fn native_handle_strict_equal(
    left: &OptionalNullable<Value>,
    right: &OptionalNullable<Value>,
) -> bool {
    match (left, right) {
        (OptionalNullable::Missing, OptionalNullable::Missing) => true,
        (OptionalNullable::Null, OptionalNullable::Null) => true,
        (OptionalNullable::Value(left), OptionalNullable::Value(right)) => {
            scalar_strict_equal(left, right)
        }
        _ => false,
    }
}

pub fn append_unique_previous_session(
    sessions: &mut Vec<AgentPersistenceHandle>,
    candidate: AgentPersistenceHandle,
) {
    let duplicate = sessions.iter().any(|session| {
        session.provider == candidate.provider
            && session.session_id == candidate.session_id
            && native_handle_strict_equal(&session.native_handle, &candidate.native_handle)
    });
    if !duplicate {
        sessions.push(candidate);
    }
}

fn scalar_strict_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => left == right,
        (Value::String(left), Value::String(right)) => left == right,
        _ => false,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentRuntimeInfo {
    pub provider: String,
    pub session_id: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub model: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub mode_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra: Option<JsonObject>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UnmatchedToolPolicy {
    Ask,
    Deny,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum PreapprovedTool {
    Mcp { server: String, tool: String },
    Tool { name: String },
}

impl PreapprovedTool {
    pub fn claude_name(&self) -> String {
        match self {
            Self::Mcp { server, tool } => format!("mcp__{server}__{tool}"),
            Self::Tool { name } => name.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SerializableToolPolicy {
    pub preapproved: Vec<PreapprovedTool>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub unmatched: Option<UnmatchedToolPolicy>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub deny_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SerializableAgentConfig {
    pub mode_id: OptionalNullable<String>,
    pub model: OptionalNullable<String>,
    pub thinking_option_id: OptionalNullable<String>,
    pub provider_options: OptionalNullable<JsonObject>,
    pub tool_policy: OptionalNullable<SerializableToolPolicy>,
    pub system_prompt: OptionalNullable<String>,
    pub mcp_servers: OptionalNullable<JsonObject>,
}

impl Default for SerializableAgentConfig {
    fn default() -> Self {
        Self {
            mode_id: OptionalNullable::Missing,
            model: OptionalNullable::Missing,
            thinking_option_id: OptionalNullable::Missing,
            provider_options: OptionalNullable::Missing,
            tool_policy: OptionalNullable::Missing,
            system_prompt: OptionalNullable::Missing,
            mcp_servers: OptionalNullable::Missing,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SerializableAgentConfigWire {
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    mode_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    model: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    thinking_option_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    feature_values: OptionalNullable<JsonObject>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    provider_options: OptionalNullable<JsonObject>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    tool_policy: OptionalNullable<SerializableToolPolicy>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    system_prompt: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    mcp_servers: OptionalNullable<JsonObject>,
}

impl<'de> Deserialize<'de> for SerializableAgentConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SerializableAgentConfigWire::deserialize(deserializer)?;
        let provider_options = if wire
            .feature_values
            .as_option()
            .is_some_and(|values| !values.is_empty())
        {
            let mut merged = wire.feature_values.as_option().cloned().unwrap_or_default();
            if let Some(explicit) = wire.provider_options.as_option() {
                for (key, value) in explicit {
                    merged.insert(key.clone(), value.clone());
                }
            }
            OptionalNullable::Value(merged)
        } else {
            wire.provider_options
        };
        Ok(Self {
            mode_id: wire.mode_id,
            model: wire.model,
            thinking_option_id: wire.thinking_option_id,
            provider_options,
            tool_policy: wire.tool_policy,
            system_prompt: wire.system_prompt,
            mcp_servers: wire.mcp_servers,
        })
    }
}

impl Serialize for SerializableAgentConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SerializableAgentConfigWire {
            mode_id: self.mode_id.clone(),
            model: self.model.clone(),
            thinking_option_id: self.thinking_option_id.clone(),
            feature_values: OptionalNullable::Missing,
            provider_options: self.provider_options.clone(),
            tool_policy: self.tool_policy.clone(),
            system_prompt: self.system_prompt.clone(),
            mcp_servers: self.mcp_servers.clone(),
        }
        .serialize(serializer)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSelectOption {
    pub id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_default: Option<bool>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<JsonObject>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FeatureDesktopTrigger {
    Icon,
    Label,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum AgentFeature {
    #[serde(rename = "toggle")]
    Toggle {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        value: bool,
    },
    #[serde(rename = "select")]
    Select {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        desktop_trigger: Option<FeatureDesktopTrigger>,
        value: RequiredNullable<String>,
        options: Vec<AgentSelectOption>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentOptionChoice {
    pub value: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum AgentOptionControl {
    #[serde(rename = "toggle")]
    Toggle {
        key: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        default_value: Option<bool>,
    },
    #[serde(rename = "select")]
    Select {
        key: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        desktop_trigger: Option<FeatureDesktopTrigger>,
        #[serde(
            default,
            deserialize_with = "optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        default_value: Option<String>,
        choices: Vec<AgentOptionChoice>,
    },
}

pub fn controls_from_features(features: &[AgentFeature]) -> Vec<AgentOptionControl> {
    features
        .iter()
        .map(|feature| match feature {
            AgentFeature::Toggle {
                id,
                label,
                description,
                tooltip,
                icon,
                value: _,
            } => AgentOptionControl::Toggle {
                key: id.clone(),
                label: label.clone(),
                description: description.clone(),
                tooltip: tooltip.clone(),
                icon: icon.clone(),
                default_value: None,
            },
            AgentFeature::Select {
                id,
                label,
                description,
                tooltip,
                icon,
                desktop_trigger,
                value: _,
                options,
            } => AgentOptionControl::Select {
                key: id.clone(),
                label: label.clone(),
                description: description.clone(),
                tooltip: tooltip.clone(),
                icon: icon.clone(),
                desktop_trigger: *desktop_trigger,
                default_value: options
                    .iter()
                    .find(|option| option.is_default == Some(true))
                    .map(|option| option.id.clone()),
                choices: options
                    .iter()
                    .map(|option| AgentOptionChoice {
                        value: option.id.clone(),
                        label: option.label.clone(),
                        description: option.description.clone(),
                    })
                    .collect(),
            },
        })
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentOwner {
    Daemon {
        #[serde(rename = "daemonId")]
        daemon_id: String,
        #[serde(rename = "executionId")]
        execution_id: String,
    },
}

impl AgentOwner {
    pub fn execution_key(&self) -> String {
        match self {
            Self::Daemon {
                daemon_id,
                execution_id,
            } => format!("{daemon_id}\0{execution_id}"),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredAgentRecord {
    pub id: String,
    pub provider: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_activity_at: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub last_user_message_at: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub title: OptionalNullable<String>,
    #[serde(default)]
    pub labels: StringRecord,
    #[serde(default)]
    pub metadata: JsonObject,
    #[serde(default = "default_closed")]
    pub last_status: AgentStatus,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_on_startup: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub last_mode_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub config: OptionalNullable<SerializableAgentConfig>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub launch_env: Option<StringRecord>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime_info: Option<AgentRuntimeInfo>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub controls: Option<Vec<AgentOptionControl>>,
    /// What the agent's session could do when it last ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_capabilities: Option<JsonObject>,
    /// The modes that session offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_available_modes: Option<Vec<Value>>,
    /// The slash commands that session offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commands: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub persistence: OptionalNullable<AgentPersistenceHandle>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_sessions: Option<Vec<AgentPersistenceHandle>>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_metrics: Option<Vec<AgentMetric>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub last_error: OptionalNullable<String>,
    /// The last turn that ended, however it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_settled_turn_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub requires_attention: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub attention_reason: OptionalNullable<AttentionReason>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub attention_timestamp: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub archived_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<AgentOwner>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStoredAgentRecord {
    id: String,
    provider: String,
    cwd: String,
    #[serde(default, deserialize_with = "optional_nonnull")]
    workspace_id: Option<String>,
    created_at: String,
    updated_at: String,
    #[serde(default, deserialize_with = "optional_nonnull")]
    last_activity_at: Option<String>,
    #[serde(default)]
    last_user_message_at: OptionalNullable<String>,
    #[serde(default)]
    title: OptionalNullable<String>,
    #[serde(default)]
    labels: StringRecord,
    #[serde(default)]
    metadata: JsonObject,
    #[serde(default = "default_closed")]
    last_status: AgentStatus,
    #[serde(default, deserialize_with = "optional_nonnull")]
    resume_on_startup: Option<bool>,
    #[serde(default)]
    last_mode_id: OptionalNullable<String>,
    #[serde(default)]
    config: OptionalNullable<SerializableAgentConfig>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    launch_env: Option<StringRecord>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    runtime_info: Option<AgentRuntimeInfo>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    controls: Option<Vec<AgentOptionControl>>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    features: Option<Vec<AgentFeature>>,
    #[serde(default)]
    last_capabilities: Value,
    #[serde(default)]
    last_available_modes: Value,
    #[serde(default)]
    last_commands: Value,
    #[serde(default)]
    persistence: OptionalNullable<AgentPersistenceHandle>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    previous_sessions: Option<Vec<AgentPersistenceHandle>>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    session_metrics: Option<Vec<AgentMetric>>,
    #[serde(default)]
    last_error: OptionalNullable<String>,
    #[serde(default)]
    last_settled_turn_id: Option<String>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    requires_attention: Option<bool>,
    #[serde(default)]
    attention_reason: OptionalNullable<AttentionReason>,
    #[serde(default)]
    attention_timestamp: OptionalNullable<String>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    internal: Option<bool>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    background: Option<bool>,
    #[serde(default)]
    archived_at: OptionalNullable<String>,
    #[serde(default, deserialize_with = "optional_nonnull")]
    owner: Option<AgentOwner>,
}

impl<'de> Deserialize<'de> for StoredAgentRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawStoredAgentRecord::deserialize(deserializer)?;
        let controls = match raw.controls {
            Some(controls) => Some(controls),
            None => raw.features.as_deref().map(controls_from_features),
        };
        Ok(Self {
            id: raw.id,
            provider: raw.provider,
            cwd: raw.cwd,
            workspace_id: raw.workspace_id,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            last_activity_at: raw.last_activity_at,
            last_user_message_at: raw.last_user_message_at,
            title: raw.title,
            labels: raw.labels,
            metadata: raw.metadata,
            last_status: raw.last_status,
            resume_on_startup: raw.resume_on_startup,
            last_mode_id: raw.last_mode_id,
            config: raw.config,
            launch_env: raw.launch_env,
            runtime_info: raw.runtime_info,
            controls,
            // An unreadable value counts as none, as upstream.
            last_capabilities: match raw.last_capabilities {
                Value::Object(flags) => Some(flags),
                _ => None,
            },
            last_available_modes: match raw.last_available_modes {
                Value::Array(modes) => Some(modes),
                _ => None,
            },
            last_commands: match raw.last_commands {
                Value::Array(commands) => Some(commands),
                _ => None,
            },
            persistence: raw.persistence,
            previous_sessions: raw.previous_sessions,
            session_metrics: raw.session_metrics,
            last_error: raw.last_error,
            last_settled_turn_id: raw.last_settled_turn_id,
            requires_attention: raw.requires_attention,
            attention_reason: raw.attention_reason,
            attention_timestamp: raw.attention_timestamp,
            internal: raw.internal,
            background: raw.background,
            archived_at: raw.archived_at,
            owner: raw.owner,
        })
    }
}

impl StoredAgentRecord {
    pub fn minimal(
        id: impl Into<String>,
        provider: impl Into<String>,
        cwd: impl Into<String>,
        now: impl Into<String>,
    ) -> Self {
        let now = now.into();
        Self {
            id: id.into(),
            provider: provider.into(),
            cwd: cwd.into(),
            workspace_id: None,
            created_at: now.clone(),
            updated_at: now,
            last_activity_at: None,
            last_user_message_at: OptionalNullable::Missing,
            title: OptionalNullable::Missing,
            labels: BTreeMap::new(),
            metadata: Map::new(),
            last_status: AgentStatus::Closed,
            resume_on_startup: None,
            last_mode_id: OptionalNullable::Missing,
            config: OptionalNullable::Missing,
            launch_env: None,
            runtime_info: None,
            controls: None,
            last_capabilities: None,
            last_available_modes: None,
            last_commands: None,
            persistence: OptionalNullable::Missing,
            previous_sessions: None,
            session_metrics: None,
            last_error: OptionalNullable::Missing,
            last_settled_turn_id: None,
            requires_attention: None,
            attention_reason: OptionalNullable::Missing,
            attention_timestamp: OptionalNullable::Missing,
            internal: None,
            background: None,
            archived_at: OptionalNullable::Missing,
            owner: None,
        }
    }
}

pub fn parse_stored_agent_record(value: Value) -> Result<StoredAgentRecord, serde_json::Error> {
    serde_json::from_value(value)
}

fn invalid_agent_id(id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("agent id is not a safe single filename component: {id:?}"),
    )
}

fn validate_agent_record_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(invalid_agent_id(id));
    }
    let mut components = Path::new(id).components();
    let valid_component = matches!(
        components.next(),
        Some(std::path::Component::Normal(component)) if component == std::ffi::OsStr::new(id)
    ) && components.next().is_none();
    if !valid_component {
        return Err(invalid_agent_id(id));
    }
    Ok(())
}

fn invalid_agent_project_dir(project_dir: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "agent cwd project directory is not a safe single filename component: {project_dir:?}"
        ),
    )
}

fn validate_agent_project_dir(project_dir: &str) -> io::Result<()> {
    let mut components = Path::new(project_dir).components();
    let valid_component = matches!(
        components.next(),
        Some(Component::Normal(component)) if component == std::ffi::OsStr::new(project_dir)
    ) && components.next().is_none();
    if !valid_component {
        return Err(invalid_agent_project_dir(project_dir));
    }
    Ok(())
}

fn validate_agent_record_destination(base_dir: &Path, destination: &Path) -> io::Result<()> {
    let lexical_inside = destination.starts_with(base_dir);
    let root = normalize_path_for_identity(&base_dir.to_string_lossy());
    let candidate = normalize_path_for_identity(&destination.to_string_lossy());
    let inside = get_relative_path_inside_root(&root, &candidate)
        .is_some_and(|relative| !relative.is_empty());
    if lexical_inside && inside {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "agent record destination escapes the agents directory: {}",
                destination.display()
            ),
        ))
    }
}

fn read_valid_agent_record(path: &Path) -> io::Result<Option<StoredAgentRecord>> {
    let text = fs::read_to_string(path)?;
    Ok(serde_json::from_str::<StoredAgentRecord>(&text)
        .ok()
        .filter(|record| validate_agent_record_id(&record.id).is_ok()))
}

fn validate_relocation_source_matches_index(
    previous_path: &Path,
    indexed_record: Option<&StoredAgentRecord>,
) -> io::Result<()> {
    let disk_record = match read_valid_agent_record(previous_path) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
        Err(error) => return Err(error),
    };
    let unchanged = match (disk_record.as_ref(), indexed_record) {
        (Some(disk_record), Some(indexed_record)) => disk_record == indexed_record,
        _ => false,
    };
    if unchanged {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "refusing to relocate agent record file {}; indexed file is externally replaced, corrupted, or malformed",
                previous_path.display()
            ),
        ))
    }
}

fn win32_root_len(cwd: &str) -> usize {
    let bytes = cwd.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return if bytes
            .get(2)
            .is_some_and(|separator| matches!(separator, b'/' | b'\\'))
        {
            3
        } else {
            2
        };
    }
    if !matches!(bytes.first(), Some(b'/' | b'\\')) {
        return 0;
    }
    if !matches!(bytes.get(1), Some(b'/' | b'\\')) {
        return 1;
    }

    // UNC roots consist of two leading separators, a server segment, a share
    // segment, and any separators immediately following the share.
    let mut index = 2;
    let mut segment_lengths = Vec::new();
    while segment_lengths.len() < 2 && index < cwd.len() {
        while index < cwd.len() && matches!(bytes[index], b'/' | b'\\') {
            index += 1;
        }
        let start = index;
        while index < cwd.len() && !matches!(bytes[index], b'/' | b'\\') {
            index += 1;
        }
        if index == start {
            break;
        }
        segment_lengths.push((start, index));
    }
    if segment_lengths.len() < 2 {
        return cwd.len();
    }
    let mut end = segment_lengths[1].1;
    while end < cwd.len() && matches!(bytes[end], b'/' | b'\\') {
        end += 1;
    }
    end
}

/// Upstream project directory naming for agent records. This intentionally
/// follows Node's `path.win32.parse` roots rather than host path parsing.
pub fn project_dir_name_from_cwd(cwd: &str) -> String {
    let root_len = win32_root_len(cwd);
    let root = &cwd[..root_len];
    let remainder = cwd[root_len..].trim_end_matches(['/', '\\']);
    let mut root_part = String::new();
    let mut last_dash = false;
    for ch in root.chars() {
        if matches!(ch, ':' | '/' | '\\') {
            if !last_dash {
                root_part.push('-');
                last_dash = true;
            }
        } else {
            root_part.push(ch);
            last_dash = false;
        }
    }
    let root_part = root_part.trim_matches('-');
    if remainder.is_empty() {
        return if root_part.is_empty() {
            "root".into()
        } else {
            root_part.into()
        };
    }
    let mut remainder_part = String::new();
    let mut last_separator = false;
    for ch in remainder.chars() {
        if matches!(ch, '/' | '\\') {
            if !last_separator {
                remainder_part.push('-');
                last_separator = true;
            }
        } else {
            remainder_part.push(ch);
            last_separator = false;
        }
    }
    if root_part.is_empty() {
        remainder_part
    } else {
        format!("{root_part}-{remainder_part}")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentSnapshotOptions {
    pub title: OptionalNullable<String>,
    pub internal: Option<bool>,
    pub previous_sessions: Option<Vec<AgentPersistenceHandle>>,
}

/// The persisted subset of a daemon-managed agent snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSnapshot {
    pub id: String,
    pub provider: String,
    pub cwd: String,
    pub workspace_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_user_message_at: OptionalNullable<String>,
    pub labels: StringRecord,
    pub metadata: JsonObject,
    pub lifecycle: AgentStatus,
    pub current_mode_id: Option<String>,
    pub config: Option<SerializableAgentConfig>,
    pub launch_env: Option<StringRecord>,
    pub runtime_info: Option<AgentRuntimeInfo>,
    pub controls: Option<Vec<AgentOptionControl>>,
    pub persistence: Option<AgentPersistenceHandle>,
    pub session_metrics: Option<Vec<AgentMetric>>,
    pub last_error: Option<String>,
    pub requires_attention: Option<bool>,
    pub attention_reason: Option<AttentionReason>,
    pub attention_timestamp: Option<String>,
    pub internal: Option<bool>,
    pub background: bool,
    pub owner: Option<AgentOwner>,
}

fn snapshot_to_record(
    snapshot: &AgentSnapshot,
    created_at: String,
    title: OptionalNullable<String>,
    internal: Option<bool>,
) -> StoredAgentRecord {
    StoredAgentRecord {
        id: snapshot.id.clone(),
        provider: snapshot.provider.clone(),
        cwd: snapshot.cwd.clone(),
        workspace_id: snapshot.workspace_id.clone(),
        created_at,
        updated_at: snapshot.updated_at.clone(),
        last_activity_at: Some(snapshot.updated_at.clone()),
        last_user_message_at: if snapshot.last_user_message_at.is_missing() {
            OptionalNullable::Null
        } else {
            snapshot.last_user_message_at.clone()
        },
        title,
        labels: snapshot.labels.clone(),
        metadata: snapshot.metadata.clone(),
        last_status: snapshot.lifecycle,
        resume_on_startup: None,
        last_mode_id: snapshot
            .current_mode_id
            .clone()
            .or_else(|| {
                snapshot
                    .config
                    .as_ref()
                    .and_then(|config| config.mode_id.as_option().cloned())
            })
            .map_or(OptionalNullable::Null, OptionalNullable::Value),
        config: snapshot
            .config
            .clone()
            .map_or(OptionalNullable::Null, OptionalNullable::Value),
        launch_env: snapshot.launch_env.clone(),
        runtime_info: snapshot.runtime_info.clone(),
        controls: snapshot.controls.clone(),
        last_capabilities: None,
        last_available_modes: None,
        last_commands: None,
        persistence: snapshot
            .persistence
            .clone()
            .map_or(OptionalNullable::Null, OptionalNullable::Value),
        previous_sessions: None,
        session_metrics: snapshot
            .session_metrics
            .clone()
            .filter(|metrics| !metrics.is_empty()),
        last_error: snapshot
            .last_error
            .clone()
            .map_or(OptionalNullable::Missing, OptionalNullable::Value),
        last_settled_turn_id: None,
        requires_attention: snapshot.requires_attention,
        attention_reason: if snapshot.requires_attention == Some(true) {
            snapshot
                .attention_reason
                .map_or(OptionalNullable::Null, OptionalNullable::Value)
        } else {
            OptionalNullable::Null
        },
        attention_timestamp: if snapshot.requires_attention == Some(true) {
            snapshot
                .attention_timestamp
                .clone()
                .map_or(OptionalNullable::Null, OptionalNullable::Value)
        } else {
            OptionalNullable::Null
        },
        internal,
        background: snapshot.background.then_some(true),
        archived_at: OptionalNullable::Missing,
        owner: snapshot.owner.clone(),
    }
}

pub fn merge_stored_agent_snapshot(
    snapshot: &AgentSnapshot,
    existing: Option<&StoredAgentRecord>,
    overrides: &AgentSnapshotOptions,
) -> StoredAgentRecord {
    let title = if overrides.title.is_missing() {
        existing
            .map(|record| record.title.clone())
            .unwrap_or(OptionalNullable::Null)
    } else {
        overrides.title.clone()
    };
    let internal = if overrides.internal.is_some() {
        overrides.internal
    } else {
        snapshot
            .internal
            .or(existing.and_then(|record| record.internal))
    };
    let mut record = snapshot_to_record(
        snapshot,
        existing
            .map(|record| record.created_at.clone())
            .unwrap_or_else(|| snapshot.created_at.clone()),
        if title.is_missing() {
            OptionalNullable::Null
        } else {
            title
        },
        internal,
    );
    if let Some(existing) = existing
        && !existing.archived_at.is_missing()
    {
        record.archived_at = existing.archived_at.clone();
    }
    record.last_settled_turn_id = existing.and_then(|record| record.last_settled_turn_id.clone());
    if let Some(existing) = existing.filter(|existing| existing.provider == record.provider) {
        record.last_capabilities = existing.last_capabilities.clone();
        record.last_available_modes = existing.last_available_modes.clone();
        record.last_commands = existing.last_commands.clone();
    }
    if existing.and_then(|record| record.background) == Some(true) {
        record.background = Some(true);
    }
    let previous_sessions = overrides
        .previous_sessions
        .clone()
        .or_else(|| existing.and_then(|record| record.previous_sessions.clone()));
    if previous_sessions
        .as_ref()
        .is_some_and(|sessions| !sessions.is_empty())
    {
        record.previous_sessions = previous_sessions;
    }
    record.resume_on_startup = Some(
        existing.and_then(|record| record.resume_on_startup) == Some(true)
            && !matches!(snapshot.lifecycle, AgentStatus::Idle | AgentStatus::Error),
    );
    record
}

#[derive(Clone)]
pub struct AgentStorage {
    base_dir: PathBuf,
    inner: Arc<Mutex<AgentStorageState>>,
    work: crate::agent_work::AgentWorkStore,
    logger: Option<AgentStorageLogger>,
}

#[derive(Default)]
struct AgentStorageState {
    loaded: bool,
    records: HashMap<String, StoredAgentRecord>,
    order: Vec<String>,
    paths: HashMap<String, PathBuf>,
    paths_by_id: HashMap<String, HashSet<PathBuf>>,
    locks: HashMap<String, Arc<Mutex<()>>>,
    deleting: HashSet<String>,
    owner_agent_ids: HashMap<String, String>,
    owner_keys_by_agent_id: HashMap<String, String>,
}

impl AgentStorage {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            inner: Arc::new(Mutex::new(AgentStorageState::default())),
            work: Default::default(),
            logger: None,
        }
    }

    pub fn with_logger(base_dir: impl Into<PathBuf>, logger: AgentStorageLogger) -> Self {
        Self {
            base_dir: base_dir.into(),
            inner: Arc::new(Mutex::new(AgentStorageState::default())),
            work: Default::default(),
            logger: Some(logger),
        }
    }

    /// The unpersisted work of every agent, shared by all clones of this storage.
    pub fn work(&self) -> &crate::agent_work::AgentWorkStore {
        &self.work
    }

    pub fn initialize(&self) -> io::Result<()> {
        if self.lock().loaded {
            return Ok(());
        }
        let mut paths = Vec::new();
        if self.base_dir.exists() {
            let mut root_files = Vec::new();
            let mut project_dirs = Vec::new();
            for entry in fs::read_dir(&self.base_dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_file()
                    && path.extension().and_then(|value| value.to_str()) == Some("json")
                {
                    root_files.push(path);
                } else if entry.file_type()?.is_dir() {
                    project_dirs.push(path);
                }
            }
            root_files.sort();
            project_dirs.sort();
            paths.extend(root_files);
            for directory in project_dirs {
                let mut nested = Vec::new();
                for entry in fs::read_dir(directory)? {
                    let entry = entry?;
                    let path = entry.path();
                    if entry.file_type()?.is_file()
                        && path.extension().and_then(|value| value.to_str()) == Some("json")
                    {
                        nested.push(path);
                    }
                }
                nested.sort();
                paths.extend(nested);
            }
        }

        let mut state = self.lock();
        if state.loaded {
            return Ok(());
        }
        state.records.clear();
        state.order.clear();
        state.paths.clear();
        state.paths_by_id.clear();
        state.owner_agent_ids.clear();
        state.owner_keys_by_agent_id.clear();
        for path in paths {
            let parsed = fs::read_to_string(&path)
                .map_err(|error| error.to_string())
                .and_then(|text| {
                    serde_json::from_str::<StoredAgentRecord>(&text)
                        .map_err(|error| error.to_string())
                })
                .and_then(|record| {
                    validate_agent_record_id(&record.id)
                        .map(|()| record)
                        .map_err(|error| error.to_string())
                });
            match parsed {
                Ok(record) => {
                    if !state.records.contains_key(&record.id) {
                        state.order.push(record.id.clone());
                    }
                    state.paths.insert(record.id.clone(), path.clone());
                    state
                        .paths_by_id
                        .entry(record.id.clone())
                        .or_default()
                        .insert(path);
                    index_owner_in_state(&mut state, &record);
                    state.records.insert(record.id.clone(), record);
                }
                Err(error) => {
                    if let Some(logger) = &self.logger {
                        logger("Skipping invalid agent record", &path, &error);
                    }
                }
            }
        }
        state.loaded = true;
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, AgentStorageState> {
        self.inner.lock().expect("agent storage mutex poisoned")
    }

    fn ensure_loaded(&self) -> io::Result<()> {
        if !self.lock().loaded {
            self.initialize()?;
        }
        Ok(())
    }

    fn agent_lock(&self, id: &str) -> Arc<Mutex<()>> {
        self.lock()
            .locks
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn flush(&self) -> io::Result<()> {
        self.ensure_loaded()
    }

    pub fn list_all(&self) -> io::Result<Vec<StoredAgentRecord>> {
        self.ensure_loaded()?;
        let state = self.lock();
        Ok(state
            .order
            .iter()
            .filter_map(|id| state.records.get(id).cloned())
            .collect())
    }

    pub fn list_active(&self) -> io::Result<Vec<StoredAgentRecord>> {
        self.list_all_with_archived(false)
    }

    pub fn list_all_with_archived(
        &self,
        include_archived: bool,
    ) -> io::Result<Vec<StoredAgentRecord>> {
        Ok(self
            .list_all()?
            .into_iter()
            .filter(|record| include_archived || record.archived_at.as_option().is_none())
            .collect())
    }

    pub fn get(&self, id: &str) -> io::Result<Option<StoredAgentRecord>> {
        self.ensure_loaded()?;
        Ok(self.lock().records.get(id).cloned())
    }

    pub fn list_by_workspace(&self, workspace_id: &str) -> io::Result<Vec<StoredAgentRecord>> {
        self.list_by_workspaces([workspace_id], true)
    }

    pub fn list_by_workspaces<I, S>(
        &self,
        workspace_ids: I,
        include_archived: bool,
    ) -> io::Result<Vec<StoredAgentRecord>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let wanted: HashSet<String> = workspace_ids
            .into_iter()
            .map(|workspace_id| workspace_id.as_ref().to_owned())
            .collect();
        Ok(self
            .list_all()?
            .into_iter()
            .filter(|record| {
                record
                    .workspace_id
                    .as_ref()
                    .is_some_and(|workspace_id| wanted.contains(workspace_id))
                    && (include_archived || record.archived_at.as_option().is_none())
            })
            .collect())
    }

    pub fn last_user_message_at_by_workspace<I, S, J, T>(
        &self,
        workspace_ids: I,
        exclude_agent_ids: J,
    ) -> io::Result<HashMap<String, String>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        J: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        let wanted: HashSet<String> = workspace_ids
            .into_iter()
            .map(|workspace_id| workspace_id.as_ref().to_owned())
            .collect();
        let excluded: HashSet<String> = exclude_agent_ids
            .into_iter()
            .map(|agent_id| agent_id.as_ref().to_owned())
            .collect();
        let mut latest = HashMap::new();
        for record in self.list_all()? {
            let Some(workspace_id) = record.workspace_id.as_ref() else {
                continue;
            };
            if !wanted.contains(workspace_id)
                || excluded.contains(&record.id)
                || record.internal == Some(true)
                || record.background == Some(true)
            {
                continue;
            }
            let Some(value) = record.last_user_message_at.as_option() else {
                continue;
            };
            let replace = latest
                .get(workspace_id)
                .is_none_or(|current: &String| value.as_str() > current.as_str());
            if replace {
                latest.insert(workspace_id.clone(), value.clone());
            }
        }
        Ok(latest)
    }

    pub fn list_by_provider_session(
        &self,
        provider: &str,
        value: &str,
    ) -> io::Result<Vec<StoredAgentRecord>> {
        self.list_by_provider_session_with_options(provider, value, false)
    }

    pub fn list_by_provider_session_with_options(
        &self,
        provider: &str,
        value: &str,
        include_previous_sessions: bool,
    ) -> io::Result<Vec<StoredAgentRecord>> {
        fn matches(handle: &AgentPersistenceHandle, provider: &str, value: &str) -> bool {
            handle.provider == provider
                && (handle.session_id == value || handle.native_id() == Some(value))
        }
        Ok(self
            .list_all()?
            .into_iter()
            .filter(|record| {
                record
                    .persistence
                    .as_option()
                    .is_some_and(|handle| matches(handle, provider, value))
                    || (include_previous_sessions
                        && record
                            .previous_sessions
                            .as_deref()
                            .unwrap_or(&[])
                            .iter()
                            .any(|handle| matches(handle, provider, value)))
            })
            .collect())
    }

    pub fn find_by_daemon_execution(
        &self,
        owner: &AgentOwner,
    ) -> io::Result<Option<StoredAgentRecord>> {
        self.ensure_loaded()?;
        let state = self.lock();
        let key = owner.execution_key();
        Ok(state
            .owner_agent_ids
            .get(&key)
            .and_then(|id| state.records.get(id).cloned()))
    }

    pub fn upsert(&self, record: StoredAgentRecord) -> io::Result<()> {
        self.mutate_record(record.id.clone(), |_| record)
    }

    pub fn mutate_record(
        &self,
        id: String,
        mutate: impl FnOnce(Option<&StoredAgentRecord>) -> StoredAgentRecord,
    ) -> io::Result<()> {
        self.mutate_record_inner(id, mutate, false)
    }

    /// Upsert a record only as an explicit repair of an unparseable file at its
    /// canonical destination. Parseable files still require the normal
    /// indexed-record equality checks.
    pub fn upsert_repairing_malformed(&self, record: StoredAgentRecord) -> io::Result<()> {
        self.mutate_record_inner(record.id.clone(), |_| record, true)
    }

    fn mutate_record_inner(
        &self,
        id: String,
        mutate: impl FnOnce(Option<&StoredAgentRecord>) -> StoredAgentRecord,
        repair_malformed: bool,
    ) -> io::Result<()> {
        validate_agent_record_id(&id)?;
        self.ensure_loaded()?;
        let agent_lock = self.agent_lock(&id);
        let _guard = agent_lock.lock().expect("agent write mutex poisoned");
        if self.lock().deleting.contains(&id) {
            return Ok(());
        }
        let existing = self.lock().records.get(&id).cloned();
        let record = mutate(existing.as_ref());
        self.write_record_inner(record, repair_malformed)
    }

    pub fn update_with(
        &self,
        id: &str,
        mutate: impl FnOnce(&mut StoredAgentRecord),
    ) -> io::Result<Option<StoredAgentRecord>> {
        validate_agent_record_id(id)?;
        self.ensure_loaded()?;
        let agent_lock = self.agent_lock(id);
        let _guard = agent_lock.lock().expect("agent write mutex poisoned");
        if self.lock().deleting.contains(id) {
            return Ok(None);
        }
        let Some(mut record) = self.lock().records.get(id).cloned() else {
            return Ok(None);
        };
        mutate(&mut record);
        self.write_record(record.clone())?;
        Ok(Some(record))
    }

    fn write_record(&self, record: StoredAgentRecord) -> io::Result<()> {
        self.write_record_inner(record, false)
    }

    fn write_record_inner(
        &self,
        record: StoredAgentRecord,
        repair_malformed: bool,
    ) -> io::Result<()> {
        validate_agent_record_id(&record.id)?;
        let id = record.id.clone();
        let project_dir = project_dir_name_from_cwd(&record.cwd);
        validate_agent_project_dir(&project_dir)?;
        let next_path = self.base_dir.join(project_dir).join(format!("{id}.json"));
        validate_agent_record_destination(&self.base_dir, &next_path)?;
        let (previous_path, next_path_indexed, indexed_record) = {
            let state = self.lock();
            let indexed = state.paths_by_id.get(&id).is_some_and(|paths| {
                paths.iter().any(|path| {
                    path.as_path() == next_path.as_path() || same_file_identity(path, &next_path)
                })
            });
            (
                state.paths.get(&id).cloned(),
                indexed,
                state.records.get(&id).cloned(),
            )
        };
        if next_path.exists() {
            let disk_record = read_valid_agent_record(&next_path)?;
            let valid_indexed_record = next_path_indexed
                && disk_record.as_ref().is_some_and(|disk_record| {
                    Some(disk_record) == indexed_record.as_ref() || disk_record == &record
                });
            let replaceable = valid_indexed_record || (repair_malformed && disk_record.is_none());
            if !replaceable {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to replace agent record file {}; file is unindexed, externally replaced, or malformed; explicit malformed-file repair is required for malformed contents",
                        next_path.display()
                    ),
                ));
            }
        }
        if let Some(previous) = previous_path
            .as_ref()
            .filter(|path| path.as_path() != next_path.as_path())
        {
            validate_relocation_source_matches_index(previous, indexed_record.as_ref())?;
        }
        write_json_file_atomic(&next_path, &record)?;

        if let Some(previous) = previous_path
            .as_ref()
            .filter(|path| path.as_path() != next_path.as_path())
            && !same_file_identity(previous, &next_path)
        {
            let _ = fs::remove_file(previous);
        }

        let mut state = self.lock();
        if !state.records.contains_key(&id) {
            state.order.push(id.clone());
        }
        state.records.insert(id.clone(), record.clone());
        state
            .paths_by_id
            .entry(id.clone())
            .or_default()
            .insert(next_path.clone());
        if let Some(previous) = previous_path.filter(|path| path.as_path() != next_path.as_path()) {
            let remove_paths_entry = if let Some(paths) = state.paths_by_id.get_mut(&id) {
                paths.remove(&previous);
                paths.is_empty()
            } else {
                false
            };
            if remove_paths_entry {
                state.paths_by_id.remove(&id);
            }
        }
        state.paths.insert(id.clone(), next_path);
        index_owner_in_state(&mut state, &record);
        Ok(())
    }

    /// True while deletion is pending and after removal, when writes are ignored.
    pub fn is_delete_fenced(&self, id: &str) -> bool {
        self.lock().deleting.contains(id)
    }

    pub fn begin_delete(&self, id: &str) {
        self.lock().deleting.insert(id.to_owned());
    }

    pub fn abandon_delete(&self, id: &str) {
        self.lock().deleting.remove(id);
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        validate_agent_record_id(id)?;
        self.ensure_loaded()?;
        self.begin_delete(id);
        let agent_lock = self.agent_lock(id);
        let _guard = agent_lock.lock().expect("agent write mutex poisoned");
        let paths = {
            let mut state = self.lock();
            state.records.remove(id);
            remove_owner_index_in_state(&mut state, id);
            state.order.retain(|existing| existing != id);
            state.paths.remove(id);
            state.paths_by_id.remove(id).unwrap_or_default()
        };
        for path in paths {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    if let Some(logger) = &self.logger {
                        logger(
                            "Failed to remove agent record file",
                            &path,
                            &error.to_string(),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn apply_snapshot(
        &self,
        snapshot: &AgentSnapshot,
        options: AgentSnapshotOptions,
    ) -> io::Result<()> {
        self.mutate_record(snapshot.id.clone(), |existing| {
            merge_stored_agent_snapshot(snapshot, existing, &options)
        })
    }

    pub fn set_title(&self, id: &str, title: Option<String>) -> io::Result<()> {
        match self.update_with(id, |record| {
            record.title = title.map_or(OptionalNullable::Null, OptionalNullable::Value);
        })? {
            Some(_) => Ok(()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Agent {id} not found"),
            )),
        }
    }
}

fn index_owner_in_state(state: &mut AgentStorageState, record: &StoredAgentRecord) {
    remove_owner_index_in_state(state, &record.id);
    if let Some(owner) = &record.owner {
        let key = owner.execution_key();
        if let Some(previous_agent_id) = state.owner_agent_ids.get(&key).cloned()
            && previous_agent_id != record.id
        {
            state.owner_keys_by_agent_id.remove(&previous_agent_id);
        }
        state.owner_agent_ids.insert(key.clone(), record.id.clone());
        state.owner_keys_by_agent_id.insert(record.id.clone(), key);
    }
}

fn remove_owner_index_in_state(state: &mut AgentStorageState, agent_id: &str) {
    let Some(key) = state.owner_keys_by_agent_id.remove(agent_id) else {
        return;
    };
    if state
        .owner_agent_ids
        .get(&key)
        .is_some_and(|id| id.as_str() == agent_id)
    {
        state.owner_agent_ids.remove(&key);
    }
}

fn same_file_identity(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(left), fs::symlink_metadata(right)) {
            (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(left), fs::canonicalize(right)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
    }
}
