//! Agent wire types for the native MVP subset.

use crate::json::{OptionalNullable, RequiredNullable};
use crate::timeline::{
    AgentTimelineCursor, AgentTimelineDirection, AgentTimelineSeqRange, AgentTimelineWindow,
};
use crate::validated::{NonEmptyString, TrimmedNonEmptyString, UuidString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;

pub type EntityMetadata = BTreeMap<String, Value>;
pub type ProviderOptions = BTreeMap<String, Value>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Initializing,
    Idle,
    Running,
    Error,
    Closed,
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
pub enum AgentActiveTurnBehavior {
    Interrupt,
    Steer,
    Queue,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilityFlags {
    pub supports_streaming: bool,
    pub supports_session_persistence: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub supports_session_listing: Option<bool>,
    pub supports_dynamic_modes: bool,
    pub supports_mcp_servers: bool,
    pub supports_reasoning_stream: bool,
    pub supports_tool_invocations: bool,
    #[serde(default)]
    pub supports_rewind_conversation: bool,
    #[serde(default)]
    pub supports_rewind_files: bool,
    #[serde(default)]
    pub supports_rewind_both: bool,
    /// Zod `.catchall(z.boolean())`: future boolean capability flags are retained.
    #[serde(flatten)]
    pub extra: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMode {
    pub id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub color_tier: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_unattended: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentUsage {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub input_tokens: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cached_input_tokens: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_tokens: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_cost_usd: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window_max_tokens: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window_used_tokens: Option<f64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMetric {
    pub label: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tone: Option<AgentMetricTone>,
}

impl<'de> Deserialize<'de> for AgentMetric {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected an agent metric object"));
        }

        #[derive(Deserialize)]
        struct AgentMetricObject {
            label: String,
            value: String,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            tone: Option<AgentMetricTone>,
        }

        let wire =
            serde_json::from_value::<AgentMetricObject>(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            label: wire.label,
            value: wire.value,
            tone: wire.tone,
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentMetricTone {
    Default,
    Ok,
    Warning,
    Danger,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSelectOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
}

impl<'de> Deserialize<'de> for AgentSelectOption {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent select option object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentSelectOptionObject {
            id: String,
            label: String,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            description: Option<String>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            is_default: Option<bool>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            metadata: Option<BTreeMap<String, Value>>,
        }

        let wire = serde_json::from_value::<AgentSelectOptionObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: wire.id,
            label: wire.label,
            description: wire.description,
            is_default: wire.is_default,
            metadata: wire.metadata,
        })
    }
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
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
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
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        desktop_trigger: Option<FeatureDesktopTrigger>,
        value: RequiredNullable<String>,
        options: Vec<AgentSelectOption>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FeatureDesktopTrigger {
    Icon,
    Label,
}

fn nested_array_has_malformed_unprunable_object_element<T>(
    value: Option<&Value>,
    is_prunable: impl Fn(&Value) -> bool,
) -> bool
where
    T: for<'de> Deserialize<'de>,
{
    value.and_then(Value::as_array).is_some_and(|items| {
        items.iter().any(|item| {
            if is_prunable(item) {
                false
            } else {
                !item.is_object() || serde_json::from_value::<T>((*item).clone()).is_err()
            }
        })
    })
}

pub(crate) fn nested_array_has_malformed_object_element<T>(value: Option<&Value>) -> bool
where
    T: for<'de> Deserialize<'de>,
{
    nested_array_has_malformed_unprunable_object_element::<T>(value, |_| false)
}

fn has_unknown_desktop_trigger(item: &Value) -> bool {
    item.get("desktopTrigger")
        .is_some_and(|trigger| !matches!(trigger.as_str(), Some("icon" | "label")))
}

pub(crate) fn feature_select_has_prunable_unknown_desktop_trigger(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("select")
        && has_unknown_desktop_trigger(item)
        && !nested_array_has_malformed_object_element::<AgentSelectOption>(item.get("options"))
}

pub(crate) fn control_select_has_prunable_unknown_desktop_trigger(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("select")
        && has_unknown_desktop_trigger(item)
        && !nested_array_has_malformed_object_element::<AgentOptionChoice>(item.get("choices"))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentOptionChoice {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl<'de> Deserialize<'de> for AgentOptionChoice {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent option choice object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentOptionChoiceObject {
            value: String,
            label: String,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            description: Option<String>,
        }

        let wire = serde_json::from_value::<AgentOptionChoiceObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            value: wire.value,
            label: wire.label,
            description: wire.description,
        })
    }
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
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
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
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        tooltip: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        desktop_trigger: Option<FeatureDesktopTrigger>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        default_value: Option<String>,
        choices: Vec<AgentOptionChoice>,
    },
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum ToolCallDetail {
    #[serde(rename = "worktree_setup")]
    WorktreeSetup {
        worktree_path: String,
        branch_name: String,
        log: String,
        commands: Vec<WorktreeSetupCommandSnapshot>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        truncated: Option<bool>,
    },
    #[serde(rename = "shell")]
    Shell {
        command: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        cwd: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        exit_code: OptionalNullable<f64>,
    },
    #[serde(rename = "read")]
    Read {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        content: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        offset: Option<f64>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        limit: Option<f64>,
    },
    #[serde(rename = "edit")]
    Edit {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        old_string: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        new_string: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        unified_diff: Option<String>,
    },
    #[serde(rename = "write")]
    Write {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        content: Option<String>,
    },
    #[serde(rename = "search")]
    Search(Box<SearchToolCallDetail>),
    #[serde(rename = "fetch")]
    Fetch(Box<FetchToolCallDetail>),
    #[serde(rename = "sub_agent")]
    SubAgent {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        sub_agent_type: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        child_session_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        log: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        actions: Option<Vec<SubAgentAction>>,
    },
    #[serde(rename = "plain_text")]
    PlainText {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        label: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        text: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        icon: Option<String>,
    },
    #[serde(rename = "plan")]
    Plan { text: String },
    #[serde(rename = "unknown")]
    Unknown { input: Value, output: Value },
}

#[derive(Deserialize)]
#[serde(
    remote = "ToolCallDetail",
    tag = "type",
    rename_all_fields = "camelCase"
)]
enum ToolCallDetailWire {
    #[serde(rename = "worktree_setup")]
    WorktreeSetup {
        worktree_path: String,
        branch_name: String,
        log: String,
        commands: Vec<WorktreeSetupCommandSnapshot>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        truncated: Option<bool>,
    },
    #[serde(rename = "shell")]
    Shell {
        command: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        cwd: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        output: Option<String>,
        #[serde(default)]
        exit_code: OptionalNullable<f64>,
    },
    #[serde(rename = "read")]
    Read {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        content: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        offset: Option<f64>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        limit: Option<f64>,
    },
    #[serde(rename = "edit")]
    Edit {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        old_string: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        new_string: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        unified_diff: Option<String>,
    },
    #[serde(rename = "write")]
    Write {
        file_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        content: Option<String>,
    },
    #[serde(rename = "search")]
    Search(Box<SearchToolCallDetail>),
    #[serde(rename = "fetch")]
    Fetch(Box<FetchToolCallDetail>),
    #[serde(rename = "sub_agent")]
    SubAgent {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        sub_agent_type: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        description: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        child_session_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        log: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        actions: Option<Vec<SubAgentAction>>,
    },
    #[serde(rename = "plain_text")]
    PlainText {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        label: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        text: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        icon: Option<String>,
    },
    #[serde(rename = "plan")]
    Plan { text: String },
    #[serde(rename = "unknown")]
    Unknown { input: Value, output: Value },
}

impl<'de> Deserialize<'de> for ToolCallDetail {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = crate::json::deserialize_object_value(deserializer)?;
        ToolCallDetailWire::deserialize(value).map_err(serde::de::Error::custom)
    }
}

const TOOL_CALL_DETAIL_TYPE_VALUES: &[&str] = &[
    "worktree_setup",
    "shell",
    "read",
    "edit",
    "write",
    "search",
    "fetch",
    "sub_agent",
    "plain_text",
    "plan",
    "unknown",
];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchToolName {
    Search,
    Grep,
    Glob,
    WebSearch,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SearchWebResult {
    pub title: String,
    pub url: String,
}

impl<'de> Deserialize<'de> for SearchWebResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected a search web result object",
            ));
        }

        #[derive(Deserialize)]
        struct SearchWebResultObject {
            title: String,
            url: String,
        }

        let wire = serde_json::from_value::<SearchWebResultObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            title: wire.title,
            url: wire.url,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SearchToolCallDetail {
    pub query: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_name: Option<SearchToolName>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub content: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_paths: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_results: Option<Vec<SearchWebResult>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub annotations: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub num_files: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub num_matches: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub duration_ms: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub duration_seconds: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub truncated: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<SearchMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchToolCallDetail {
    pub url: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub result: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub code_text: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub bytes: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub duration_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubAgentAction {
    pub index: u64,
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl<'de> Deserialize<'de> for SubAgentAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected a sub-agent action object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SubAgentActionObject {
            #[serde(deserialize_with = "deserialize_positive_u64")]
            index: u64,
            tool_name: String,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            summary: Option<String>,
        }

        let wire = serde_json::from_value::<SubAgentActionObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            index: wire.index,
            tool_name: wire.tool_name,
            summary: wire.summary,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSetupCommandSnapshot {
    pub index: u64,
    pub command: String,
    pub cwd: String,
    pub log: String,
    pub status: SetupCommandStatus,
    pub exit_code: RequiredNullable<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

impl<'de> Deserialize<'de> for WorktreeSetupCommandSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected a worktree setup command object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct WorktreeSetupCommandSnapshotObject {
            #[serde(deserialize_with = "deserialize_positive_u64")]
            index: u64,
            command: String,
            cwd: String,
            #[serde(default)]
            log: String,
            status: SetupCommandStatus,
            exit_code: RequiredNullable<f64>,
            #[serde(default, deserialize_with = "deserialize_optional_nonnegative_f64")]
            duration_ms: Option<f64>,
        }

        let wire = serde_json::from_value::<WorktreeSetupCommandSnapshotObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            index: wire.index,
            command: wire.command,
            cwd: wire.cwd,
            log: wire.log,
            status: wire.status,
            exit_code: wire.exit_code,
            duration_ms: wire.duration_ms,
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SetupCommandStatus {
    Running,
    Completed,
    Failed,
}

const SETUP_COMMAND_STATUS_VALUES: &[&str] = &["running", "completed", "failed"];

impl<'de> Deserialize<'de> for SetupCommandStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            _ => Err(serde::de::Error::unknown_variant(
                value.as_str(),
                SETUP_COMMAND_STATUS_VALUES,
            )),
        }
    }
}

pub(crate) fn worktree_setup_command_has_prunable_unknown_status(value: &Value) -> bool {
    value.is_object() && has_unknown_enum_field(value, "status", SETUP_COMMAND_STATUS_VALUES)
}

pub(crate) fn worktree_setup_command_has_unknown_string_status(value: &Value) -> bool {
    value.is_object()
        && value
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| !SETUP_COMMAND_STATUS_VALUES.contains(&status))
}

fn prune_permission_detail_commands_with_unknown_status(detail: &mut Value) {
    if detail.get("type").and_then(Value::as_str) != Some("worktree_setup") {
        return;
    }
    if let Some(commands) = detail.get_mut("commands").and_then(Value::as_array_mut) {
        commands.retain(|command| !worktree_setup_command_has_prunable_unknown_status(command));
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPermissionAction {
    pub id: String,
    pub label: String,
    pub behavior: PermissionActionBehavior,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<PermissionActionVariant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent: Option<PermissionActionIntent>,
}

impl<'de> Deserialize<'de> for AgentPermissionAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent permission action object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentPermissionActionObject {
            id: String,
            label: String,
            behavior: PermissionActionBehavior,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            variant: Option<PermissionActionVariant>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            intent: Option<PermissionActionIntent>,
        }

        let wire = serde_json::from_value::<AgentPermissionActionObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: wire.id,
            label: wire.label,
            behavior: wire.behavior,
            variant: wire.variant,
            intent: wire.intent,
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActionBehavior {
    Allow,
    Deny,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActionVariant {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActionIntent {
    Implement,
    ImplementResume,
    Dismiss,
}

const PERMISSION_ACTION_BEHAVIOR_VALUES: &[&str] = &["allow", "deny"];
const PERMISSION_ACTION_VARIANT_VALUES: &[&str] = &["primary", "secondary", "danger"];
const PERMISSION_ACTION_INTENT_VALUES: &[&str] = &["implement", "implement_resume", "dismiss"];

fn has_unknown_enum_field(value: &Value, field: &str, known_values: &[&str]) -> bool {
    value.get(field).is_some_and(|enum_value| {
        !enum_value
            .as_str()
            .is_some_and(|enum_value| known_values.contains(&enum_value))
    })
}

pub(crate) fn permission_action_has_prunable_unknown_enum(value: &Value) -> bool {
    value.is_object()
        && (has_unknown_enum_field(value, "behavior", PERMISSION_ACTION_BEHAVIOR_VALUES)
            || has_unknown_enum_field(value, "variant", PERMISSION_ACTION_VARIANT_VALUES)
            || has_unknown_enum_field(value, "intent", PERMISSION_ACTION_INTENT_VALUES))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "behavior", rename_all_fields = "camelCase")]
pub enum AgentPermissionResponse {
    #[serde(rename = "allow")]
    Allow {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        selected_action_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        updated_input: Option<BTreeMap<String, Value>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        updated_permissions: Option<Vec<BTreeMap<String, Value>>>,
    },
    #[serde(rename = "deny")]
    Deny {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        selected_action_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        message: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        interrupt: Option<bool>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPermissionRequest {
    pub id: String,
    pub provider: String,
    pub name: String,
    /// Set when the request is for an MCP tool.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp: Option<McpToolIdentity>,
    pub kind: PermissionRequestKind,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "deserialize_permission_tool_call_detail",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<ToolCallDetail>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub suggestions: Option<Vec<BTreeMap<String, Value>>>,
    #[serde(
        default,
        deserialize_with = "deserialize_agent_permission_actions",
        skip_serializing_if = "Option::is_none"
    )]
    pub actions: Option<Vec<AgentPermissionAction>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRequestKind {
    Tool,
    Plan,
    Question,
    Mode,
    Other,
}

const PERMISSION_REQUEST_KIND_VALUES: &[&str] = &["tool", "plan", "question", "mode", "other"];

fn has_unknown_permission_request_kind(value: &Value) -> bool {
    value.get("kind").is_some_and(|kind| {
        !kind
            .as_str()
            .is_some_and(|kind| PERMISSION_REQUEST_KIND_VALUES.contains(&kind))
    })
}

fn has_known_permission_request_kind(value: &Value) -> bool {
    value
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| PERMISSION_REQUEST_KIND_VALUES.contains(&kind))
}

fn has_unknown_permission_request_string_kind(value: &Value) -> bool {
    value
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| !PERMISSION_REQUEST_KIND_VALUES.contains(&kind))
}

fn permission_detail_has_prunable_unknown_type(value: &Value) -> bool {
    value.get("detail").is_some_and(|detail| {
        crate::json::has_unknown_variant_discriminator(detail, "type", TOOL_CALL_DETAIL_TYPE_VALUES)
    })
}

pub(crate) fn permission_detail_has_unknown_string_type(value: &Value) -> bool {
    value.get("detail").is_some_and(|detail| {
        detail.is_object()
            && detail
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|detail_type| !TOOL_CALL_DETAIL_TYPE_VALUES.contains(&detail_type))
    })
}

fn nested_array_has_malformed_string_element(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|item| !item.is_string()))
}

fn permission_detail_has_malformed_nested_list_element(value: &Value) -> bool {
    let Some(detail) = value.get("detail") else {
        return false;
    };
    match detail.get("type").and_then(Value::as_str) {
        Some("worktree_setup") => {
            nested_array_has_malformed_unprunable_object_element::<WorktreeSetupCommandSnapshot>(
                detail.get("commands"),
                worktree_setup_command_has_prunable_unknown_status,
            )
        }
        Some("search") => {
            nested_array_has_malformed_string_element(detail.get("filePaths"))
                || nested_array_has_malformed_object_element::<SearchWebResult>(
                    detail.get("webResults"),
                )
                || nested_array_has_malformed_string_element(detail.get("annotations"))
        }
        Some("sub_agent") => {
            nested_array_has_malformed_object_element::<SubAgentAction>(detail.get("actions"))
        }
        _ => false,
    }
}

fn permission_request_has_malformed_nested_element(value: &Value) -> bool {
    permission_detail_has_malformed_nested_list_element(value)
        || nested_array_has_malformed_unprunable_object_element::<AgentPermissionAction>(
            value.get("actions"),
            permission_action_has_prunable_unknown_enum,
        )
        || nested_array_has_malformed_object_element::<BTreeMap<String, Value>>(
            value.get("suggestions"),
        )
}

pub(crate) fn permission_request_has_skippable_unknown_kind(value: &Value) -> bool {
    value.is_object()
        && has_unknown_permission_request_string_kind(value)
        && !permission_request_has_malformed_nested_element(value)
}

pub(crate) fn permission_request_has_prunable_unknown_kind(value: &Value) -> bool {
    (has_unknown_permission_request_kind(value)
        || (has_known_permission_request_kind(value)
            && permission_detail_has_prunable_unknown_type(value)))
        && !permission_request_has_malformed_nested_element(value)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AgentMessageEvent {
    Message,
    Finished,
    Errored,
    PermissionRequired,
    Closed,
}

const AGENT_MESSAGE_EVENT_VALUES: &[&str] = &[
    "message",
    "finished",
    "errored",
    "permission-required",
    "closed",
];

impl<'de> Deserialize<'de> for AgentMessageEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "message" => Ok(Self::Message),
            "finished" => Ok(Self::Finished),
            "errored" => Ok(Self::Errored),
            "permission-required" => Ok(Self::PermissionRequired),
            "closed" => Ok(Self::Closed),
            _ => Err(serde::de::Error::unknown_variant(
                value.as_str(),
                AGENT_MESSAGE_EVENT_VALUES,
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMessageSender {
    pub id: NonEmptyString,
    pub server_id: Option<String>,
    pub title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentMessageSenderWire<'a> {
    id: &'a NonEmptyString,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
}

impl Serialize for AgentMessageSender {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.server_id.as_deref().is_some_and(str::is_empty) {
            return Err(<S::Error as serde::ser::Error>::custom(
                "agent message sender serverId must be non-empty",
            ));
        }
        if self.title.as_deref().is_some_and(str::is_empty) {
            return Err(<S::Error as serde::ser::Error>::custom(
                "agent message sender title must be non-empty",
            ));
        }

        AgentMessageSenderWire {
            id: &self.id,
            server_id: self.server_id.as_deref(),
            title: self.title.as_deref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentMessageSender {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent message sender object",
            ));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentMessageSenderObject {
            id: NonEmptyString,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            server_id: Option<NonEmptyString>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            title: Option<NonEmptyString>,
        }

        let wire = serde_json::from_value::<AgentMessageSenderObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: wire.id,
            server_id: wire.server_id.map(NonEmptyString::into_string),
            title: wire.title.map(NonEmptyString::into_string),
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessage {
    pub event: AgentMessageEvent,
    pub sender: AgentMessageSender,
    pub text: String,
}

impl<'de> Deserialize<'de> for AgentMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected an agent message object"));
        }

        #[derive(Deserialize)]
        struct AgentMessageObject {
            event: AgentMessageEvent,
            sender: AgentMessageSender,
            text: String,
        }

        let wire = serde_json::from_value::<AgentMessageObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            event: wire.event,
            sender: wire.sender,
            text: wire.text,
        })
    }
}

/// Upstream `McpToolIdentitySchema`: the configured server and tool behind an MCP call.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolIdentity {
    pub server: String,
    pub tool: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentTimelineItem {
    UserMessage {
        text: String,
        message_id: Option<String>,
        client_message_id: Option<String>,
        images: Option<Vec<UploadedImage>>,
        /// The person who wrote it, on a daemon with accounts.
        author: Option<UserMessageAuthor>,
    },
    AssistantMessage {
        text: String,
        message_id: Option<String>,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        agent_message: Option<Box<AgentMessage>>,
        call_id: String,
        name: String,
        mcp: Option<Box<McpToolIdentity>>,
        detail: ToolCallDetail,
        metadata: Option<BTreeMap<String, Value>>,
        status: ToolCallStatus,
        error: Value,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    Error {
        message: String,
    },
    Notification {
        level: NotificationLevel,
        message: String,
    },
    Compaction {
        status: CompactionStatus,
        trigger: Option<CompactionTrigger>,
        pre_tokens: Option<f64>,
    },
    Plugin {
        id: String,
        plugin_id: crate::validated::PluginId,
        kind: String,
        version: f64,
        data: Value,
    },
    ProviderSwitch {
        from_provider: String,
        to_provider: String,
        from_model: OptionalNullable<String>,
        to_model: OptionalNullable<String>,
        from_session_id: OptionalNullable<String>,
        to_session_id: OptionalNullable<String>,
        context: ProviderSwitchContext,
    },
}

fn invalid_tool_call_status_error_message(
    status: ToolCallStatus,
    error: &Value,
) -> Option<&'static str> {
    match (status, error.is_null()) {
        (ToolCallStatus::Failed, true) => Some("failed tool call requires a non-null error"),
        (ToolCallStatus::Running | ToolCallStatus::Completed | ToolCallStatus::Canceled, false) => {
            Some("running, completed, and canceled tool calls require a null error")
        }
        _ => None,
    }
}

fn validate_tool_call_status_error<E: serde::de::Error>(
    status: ToolCallStatus,
    error: &Value,
) -> Result<(), E> {
    if let Some(message) = invalid_tool_call_status_error_message(status, error) {
        Err(E::custom(message))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
enum AgentTimelineItemWire {
    #[serde(rename = "user_message")]
    UserMessage {
        text: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        message_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        client_message_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        images: Option<Vec<UploadedImage>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        author: Option<UserMessageAuthor>,
    },
    #[serde(rename = "assistant_message")]
    AssistantMessage {
        text: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        message_id: Option<String>,
    },
    #[serde(rename = "reasoning")]
    Reasoning { text: String },
    #[serde(rename = "tool_call")]
    ToolCall {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        agent_message: Option<Box<AgentMessage>>,
        call_id: String,
        name: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        mcp: Option<Box<McpToolIdentity>>,
        detail: ToolCallDetail,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        metadata: Option<BTreeMap<String, Value>>,
        status: ToolCallStatus,
        error: Value,
    },
    #[serde(rename = "todo")]
    Todo {
        #[serde(deserialize_with = "crate::agent::deserialize_todo_items")]
        items: Vec<TodoItem>,
    },
    #[serde(rename = "error")]
    Error { message: String },
    #[serde(rename = "notification")]
    Notification {
        level: NotificationLevel,
        message: String,
    },
    #[serde(rename = "compaction")]
    Compaction {
        status: CompactionStatus,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        trigger: Option<CompactionTrigger>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        pre_tokens: Option<f64>,
    },
    #[serde(rename = "plugin")]
    Plugin {
        id: String,
        plugin_id: crate::validated::PluginId,
        kind: String,
        version: f64,
        data: Value,
    },
    #[serde(rename = "provider_switch")]
    ProviderSwitch {
        from_provider: String,
        to_provider: String,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        from_model: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        to_model: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        from_session_id: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        to_session_id: OptionalNullable<String>,
        context: ProviderSwitchContext,
    },
}

impl From<AgentTimelineItem> for AgentTimelineItemWire {
    fn from(item: AgentTimelineItem) -> Self {
        match item {
            AgentTimelineItem::UserMessage {
                text,
                message_id,
                client_message_id,
                images,
                author,
            } => Self::UserMessage {
                text,
                message_id,
                client_message_id,
                images,
                author,
            },
            AgentTimelineItem::AssistantMessage { text, message_id } => {
                Self::AssistantMessage { text, message_id }
            }
            AgentTimelineItem::Reasoning { text } => Self::Reasoning { text },
            AgentTimelineItem::ToolCall {
                agent_message,
                call_id,
                name,
                mcp,
                detail,
                metadata,
                status,
                error,
            } => Self::ToolCall {
                agent_message,
                call_id,
                name,
                mcp,
                detail,
                metadata,
                status,
                error,
            },
            AgentTimelineItem::Todo { items } => Self::Todo { items },
            AgentTimelineItem::Error { message } => Self::Error { message },
            AgentTimelineItem::Notification { level, message } => {
                Self::Notification { level, message }
            }
            AgentTimelineItem::Compaction {
                status,
                trigger,
                pre_tokens,
            } => Self::Compaction {
                status,
                trigger,
                pre_tokens,
            },
            AgentTimelineItem::Plugin {
                id,
                plugin_id,
                kind,
                version,
                data,
            } => Self::Plugin {
                id,
                plugin_id,
                kind,
                version,
                data,
            },
            AgentTimelineItem::ProviderSwitch {
                from_provider,
                to_provider,
                from_model,
                to_model,
                from_session_id,
                to_session_id,
                context,
            } => Self::ProviderSwitch {
                from_provider,
                to_provider,
                from_model,
                to_model,
                from_session_id,
                to_session_id,
                context,
            },
        }
    }
}

impl Serialize for AgentTimelineItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::ToolCall { status, error, .. } = self
            && let Some(message) = invalid_tool_call_status_error_message(*status, error)
        {
            return Err(<S::Error as serde::ser::Error>::custom(message));
        }
        AgentTimelineItemWire::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentTimelineItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire: AgentTimelineItemWire = crate::json::deserialize_object(deserializer)?;
        match wire {
            AgentTimelineItemWire::UserMessage {
                text,
                message_id,
                client_message_id,
                images,
                author,
            } => Ok(Self::UserMessage {
                text,
                message_id,
                client_message_id,
                images,
                author,
            }),
            AgentTimelineItemWire::AssistantMessage { text, message_id } => {
                Ok(Self::AssistantMessage { text, message_id })
            }
            AgentTimelineItemWire::Reasoning { text } => Ok(Self::Reasoning { text }),
            AgentTimelineItemWire::ToolCall {
                agent_message,
                call_id,
                name,
                mcp,
                detail,
                metadata,
                status,
                error,
            } => {
                validate_tool_call_status_error::<D::Error>(status, &error)?;
                Ok(Self::ToolCall {
                    agent_message,
                    call_id,
                    name,
                    mcp,
                    detail,
                    metadata,
                    status,
                    error,
                })
            }
            AgentTimelineItemWire::Todo { items } => Ok(Self::Todo { items }),
            AgentTimelineItemWire::Error { message } => Ok(Self::Error { message }),
            AgentTimelineItemWire::Notification { level, message } => {
                Ok(Self::Notification { level, message })
            }
            AgentTimelineItemWire::Compaction {
                status,
                trigger,
                pre_tokens,
            } => Ok(Self::Compaction {
                status,
                trigger,
                pre_tokens,
            }),
            AgentTimelineItemWire::Plugin {
                id,
                plugin_id,
                kind,
                version,
                data,
            } => Ok(Self::Plugin {
                id,
                plugin_id,
                kind,
                version,
                data,
            }),
            AgentTimelineItemWire::ProviderSwitch {
                from_provider,
                to_provider,
                from_model,
                to_model,
                from_session_id,
                to_session_id,
                context,
            } => Ok(Self::ProviderSwitch {
                from_provider,
                to_provider,
                from_model,
                to_model,
                from_session_id,
                to_session_id,
                context,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

const TOOL_CALL_STATUS_VALUES: &[&str] = &["running", "completed", "failed", "canceled"];

impl<'de> Deserialize<'de> for ToolCallStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "canceled" => Ok(Self::Canceled),
            _ => Err(serde::de::Error::unknown_variant(
                value.as_str(),
                TOOL_CALL_STATUS_VALUES,
            )),
        }
    }
}

/// The account that wrote a prompt, as it looked then.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserMessageAuthor {
    pub account_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub avatar_revision: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UploadedImage {
    pub id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub text: String,
    pub completed: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<TodoStatus>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_form: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

pub(crate) fn has_unknown_todo_status(value: &Value) -> bool {
    value.get("status").is_some_and(|status| {
        !matches!(
            status.as_str(),
            Some("pending" | "in_progress" | "completed")
        )
    })
}

fn deserialize_todo_items<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TodoItem>, D::Error> {
    let values = Vec::<Value>::deserialize(deserializer)?;
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        if has_unknown_todo_status(&value) {
            continue;
        }
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected a todo item object"));
        }
        output.push(TodoItem::deserialize(value).map_err(serde::de::Error::custom)?);
    }
    Ok(output)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    Loading,
    Completed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Auto,
    Manual,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSwitchContext {
    pub included_items: u64,
    pub truncated: bool,
    pub char_count: u64,
    pub budget_chars: u64,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub omitted_reasons: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSubagentState {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: ProviderSubagentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderBackgroundTask {
    pub task_id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub can_stop: bool,
}

/// What a provider reports about its session's settings.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSessionConfig {
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    /// The options that changed. `null` returns an option to the provider's default.
    pub options: ProviderOptions,
    pub controls: Vec<AgentOptionControl>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum AgentStreamEvent {
    #[serde(rename = "thread_started")]
    ThreadStarted {
        session_id: String,
        provider: String,
    },
    #[serde(rename = "turn_started")]
    TurnStarted {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_id: Option<String>,
    },
    #[serde(rename = "turn_completed")]
    TurnCompleted {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        usage: Option<AgentUsage>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        metrics: Option<Vec<AgentMetric>>,
    },
    #[serde(rename = "turn_failed")]
    TurnFailed {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_id: Option<String>,
        error: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        code: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        diagnostic: Option<String>,
    },
    #[serde(rename = "turn_canceled")]
    TurnCanceled {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_id: Option<String>,
        reason: String,
    },
    #[serde(rename = "timeline")]
    Timeline {
        provider: String,
        item: Box<AgentTimelineItem>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        turn_metrics: Option<Vec<AgentMetric>>,
    },
    #[serde(rename = "permission_requested")]
    PermissionRequested {
        provider: String,
        request: Box<AgentPermissionRequest>,
    },
    #[serde(rename = "permission_resolved")]
    PermissionResolved {
        provider: String,
        request_id: String,
        resolution: AgentPermissionResponse,
    },
    #[serde(rename = "attention_required")]
    AttentionRequired {
        provider: String,
        reason: AttentionReason,
        timestamp: String,
        should_notify: bool,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        notification: Option<AttentionNotification>,
    },
    #[serde(rename = "usage_updated")]
    UsageUpdated {
        provider: String,
        usage: AgentUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "mode_changed")]
    ModeChanged {
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_mode_id: Option<String>,
        available_modes: Vec<AgentMode>,
    },
    /// The settings a provider session now runs with, which it can change by itself.
    #[serde(rename = "session_config_changed")]
    SessionConfigChanged {
        provider: String,
        config: Box<ProviderSessionConfig>,
    },
    /// Replaces the metrics shown for the session.
    #[serde(rename = "session_metrics_updated")]
    SessionMetricsUpdated {
        provider: String,
        metrics: Vec<AgentMetric>,
    },
    #[serde(rename = "provider_subagent_upserted")]
    ProviderSubagentUpserted {
        provider: String,
        subagent: ProviderSubagentState,
    },
    #[serde(rename = "provider_subagent_timeline")]
    ProviderSubagentTimeline {
        provider: String,
        subagent_id: String,
        item: AgentTimelineItem,
    },
    #[serde(rename = "background_work_changed")]
    BackgroundWorkChanged {
        provider: String,
        items: Vec<ProviderBackgroundTask>,
    },
}

impl AgentStreamEvent {
    /// Provider state changes consumed by the daemon and excluded from `agent_stream`.
    pub fn is_internal_provider_event(&self) -> bool {
        matches!(
            self,
            Self::UsageUpdated { .. }
                | Self::ModeChanged { .. }
                | Self::SessionConfigChanged { .. }
                | Self::SessionMetricsUpdated { .. }
                | Self::ProviderSubagentUpserted { .. }
                | Self::ProviderSubagentTimeline { .. }
                | Self::BackgroundWorkChanged { .. }
        )
    }
}

#[derive(Deserialize)]
#[serde(
    remote = "AgentStreamEvent",
    tag = "type",
    rename_all_fields = "camelCase"
)]
enum AgentStreamEventWire {
    #[serde(rename = "thread_started")]
    ThreadStarted {
        session_id: String,
        provider: String,
    },
    #[serde(rename = "turn_started")]
    TurnStarted {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_id: Option<String>,
    },
    #[serde(rename = "turn_completed")]
    TurnCompleted {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        usage: Option<AgentUsage>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        metrics: Option<Vec<AgentMetric>>,
    },
    #[serde(rename = "turn_failed")]
    TurnFailed {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_id: Option<String>,
        error: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        code: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        diagnostic: Option<String>,
    },
    #[serde(rename = "turn_canceled")]
    TurnCanceled {
        provider: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_id: Option<String>,
        reason: String,
    },
    #[serde(rename = "timeline")]
    Timeline {
        provider: String,
        item: Box<AgentTimelineItem>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        turn_metrics: Option<Vec<AgentMetric>>,
    },
    #[serde(rename = "permission_requested")]
    PermissionRequested {
        provider: String,
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        request: Box<AgentPermissionRequest>,
    },
    #[serde(rename = "permission_resolved")]
    PermissionResolved {
        provider: String,
        request_id: String,
        resolution: AgentPermissionResponse,
    },
    #[serde(rename = "attention_required")]
    AttentionRequired {
        provider: String,
        reason: AttentionReason,
        timestamp: String,
        should_notify: bool,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull"
        )]
        notification: Option<AttentionNotification>,
    },
    #[serde(rename = "usage_updated")]
    UsageUpdated {
        provider: String,
        usage: AgentUsage,
        turn_id: Option<String>,
    },
    #[serde(rename = "mode_changed")]
    ModeChanged {
        provider: String,
        current_mode_id: Option<String>,
        available_modes: Vec<AgentMode>,
    },
    #[serde(rename = "provider_subagent_upserted")]
    ProviderSubagentUpserted {
        provider: String,
        subagent: ProviderSubagentState,
    },
    #[serde(rename = "provider_subagent_timeline")]
    ProviderSubagentTimeline {
        provider: String,
        subagent_id: String,
        item: AgentTimelineItem,
    },
    #[serde(rename = "background_work_changed")]
    BackgroundWorkChanged {
        provider: String,
        items: Vec<ProviderBackgroundTask>,
    },
}

impl<'de> Deserialize<'de> for AgentStreamEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = crate::json::deserialize_object_value(deserializer)?;
        AgentStreamEventWire::deserialize(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttentionNotification {
    pub title: String,
    pub body: String,
    pub data: AttentionNotificationData,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttentionNotificationData {
    pub server_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub agent_id: String,
    pub reason: AttentionReason,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPersistenceHandle {
    pub provider: String,
    pub session_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub native_handle: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResumeAgentRequestPayload {
    /// Missing and null handles are reported by the daemon.
    #[serde(default)]
    pub handle: Option<AgentPersistenceHandle>,
    /// Partial AgentSessionConfig.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub overrides: Option<serde_json::Map<String, Value>>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshAgentRequestPayload {
    pub agent_id: String,
    pub request_id: String,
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
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActiveTurn {
    pub turn_id: String,
    pub started_at: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackgroundWorkSummary {
    pub count: u64,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub running_count: Option<u64>,
    /// How many of the items are active heartbeats, which never count as running.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub heartbeat_count: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSnapshot {
    pub id: String,
    pub provider: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub model: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_agent_features",
        skip_serializing_if = "Option::is_none"
    )]
    pub features: Option<Vec<AgentFeature>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<ProviderOptions>,
    #[serde(
        default,
        deserialize_with = "deserialize_agent_controls",
        skip_serializing_if = "Option::is_none"
    )]
    pub controls: Option<Vec<AgentOptionControl>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub effective_thinking_option_id: OptionalNullable<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_user_message_at: RequiredNullable<String>,
    pub status: AgentStatus,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub background_work: Option<AgentBackgroundWorkSummary>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub waiting_on: Option<u64>,
    /// `waitingOn` without the agents of other hosts. Older daemons omit it.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_waiting_on: Option<u64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub active_turn: OptionalNullable<AgentActiveTurn>,
    pub capabilities: AgentCapabilityFlags,
    pub current_mode_id: RequiredNullable<String>,
    pub available_modes: Vec<AgentMode>,
    #[serde(deserialize_with = "deserialize_agent_pending_permissions")]
    pub pending_permissions: Vec<AgentPermissionRequest>,
    pub persistence: RequiredNullable<AgentPersistenceHandle>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime_info: Option<AgentRuntimeInfo>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub usage_scope_key: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_usage: Option<AgentUsage>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_metrics: Option<Vec<AgentMetric>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_error: Option<String>,
    pub title: RequiredNullable<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub requires_attention: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub attention_reason: OptionalNullable<AttentionReason>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub attention_timestamp: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub archived_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_unavailable: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<bool>,
}

fn decode_object_array_skipping<T, E>(
    values: Vec<Value>,
    mut should_skip: impl FnMut(&Value) -> bool,
) -> Result<Vec<T>, E>
where
    T: for<'de> Deserialize<'de>,
    E: serde::de::Error,
{
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        if should_skip(&value) {
            continue;
        }
        if !value.is_object() {
            return Err(E::custom("expected an object array element"));
        }
        output.push(T::deserialize(value).map_err(E::custom)?);
    }
    Ok(output)
}

fn deserialize_optional_object_array_skipping<'de, D, T>(
    deserializer: D,
    should_skip: impl FnMut(&Value) -> bool,
) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'value> Deserialize<'value>,
{
    let values: Option<Vec<Value>> = crate::json::deserialize_optional_nonnull(deserializer)?;
    let Some(values) = values else {
        return Ok(None);
    };
    decode_object_array_skipping(values, should_skip).map(Some)
}

fn deserialize_agent_features<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<AgentFeature>>, D::Error> {
    deserialize_optional_object_array_skipping(deserializer, |value| {
        crate::json::has_unknown_variant_discriminator(value, "type", &["toggle", "select"])
            || feature_select_has_prunable_unknown_desktop_trigger(value)
    })
}

fn deserialize_agent_controls<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<AgentOptionControl>>, D::Error> {
    deserialize_optional_object_array_skipping(deserializer, |value| {
        crate::json::has_unknown_variant_discriminator(value, "type", &["toggle", "select"])
            || control_select_has_prunable_unknown_desktop_trigger(value)
    })
}

fn deserialize_permission_tool_call_detail<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ToolCallDetail>, D::Error> {
    let detail: Option<Value> = crate::json::deserialize_optional_nonnull(deserializer)?;
    let Some(mut detail) = detail else {
        return Ok(None);
    };
    prune_permission_detail_commands_with_unknown_status(&mut detail);
    crate::json::decode_object::<ToolCallDetail, D::Error>(detail).map(Some)
}

fn deserialize_agent_permission_actions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<AgentPermissionAction>>, D::Error> {
    deserialize_optional_object_array_skipping(
        deserializer,
        permission_action_has_prunable_unknown_enum,
    )
}

fn deserialize_agent_pending_permissions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<AgentPermissionRequest>, D::Error> {
    let values = Vec::<Value>::deserialize(deserializer)?;
    decode_object_array_skipping(values, permission_request_has_prunable_unknown_kind)
}

// Attachments and creation/send configuration.

/// The only text attachment context kind retained by upstream normalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatHistoryContextKind;

impl Serialize for ChatHistoryContextKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("chat_history")
    }
}

impl<'de> Deserialize<'de> for ChatHistoryContextKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "chat_history" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected chat_history"))
        }
    }
}

fn deserialize_text_context_kind<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ChatHistoryContextKind>, D::Error> {
    let value: Option<String> = crate::json::deserialize_optional_nonnull(deserializer)?;
    Ok(match value.as_deref() {
        Some("chat_history") => Some(ChatHistoryContextKind),
        Some(_) | None => None,
    })
}

fn deserialize_positive_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    crate::json::positive_js_safe_u64(&number)
        .ok_or_else(|| serde::de::Error::custom("expected a positive JavaScript-safe integer"))
}

fn deserialize_optional_nonnegative_f64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let value: Option<f64> = crate::json::deserialize_optional_nonnull(deserializer)?;
    if value.is_some_and(|number| number < 0.0) {
        return Err(serde::de::Error::custom("expected a nonnegative number"));
    }
    Ok(value)
}

fn deserialize_nonnegative_js_safe_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    crate::json::nonnegative_js_safe_u64(&number)
        .ok_or_else(|| serde::de::Error::custom("expected a nonnegative JavaScript-safe integer"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum AgentAttachment {
    #[serde(rename = "forge_change_request")]
    ForgeChangeRequest {
        mime_type: ForgeChangeRequestMime,
        #[serde(default = "default_forge")]
        forge: String,
        #[serde(deserialize_with = "deserialize_positive_u64")]
        number: u64,
        title: String,
        url: String,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        body: OptionalNullable<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        project_path: Option<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        base_ref_name: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        head_ref_name: OptionalNullable<String>,
    },
    #[serde(rename = "forge_issue")]
    ForgeIssue {
        mime_type: ForgeIssueMime,
        #[serde(default = "default_forge")]
        forge: String,
        #[serde(deserialize_with = "deserialize_positive_u64")]
        number: u64,
        title: String,
        url: String,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        body: OptionalNullable<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        project_path: Option<String>,
    },
    #[serde(rename = "github_pr")]
    GitHubPr {
        mime_type: GitHubPrMime,
        #[serde(deserialize_with = "deserialize_positive_u64")]
        number: u64,
        title: String,
        url: String,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        body: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        base_ref_name: OptionalNullable<String>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        head_ref_name: OptionalNullable<String>,
    },
    #[serde(rename = "github_issue")]
    GitHubIssue {
        mime_type: GitHubIssueMime,
        #[serde(deserialize_with = "deserialize_positive_u64")]
        number: u64,
        title: String,
        url: String,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        body: OptionalNullable<String>,
    },
    #[serde(rename = "text")]
    Text {
        mime_type: TextMime,
        #[serde(
            default,
            deserialize_with = "deserialize_text_context_kind",
            skip_serializing_if = "Option::is_none"
        )]
        context_kind: Option<ChatHistoryContextKind>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        title: OptionalNullable<String>,
        text: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        external_resource: Option<ExternalResourceAttachmentMetadata>,
    },
    #[serde(rename = "review")]
    Review {
        mime_type: ReviewMime,
        cwd: String,
        mode: ReviewMode,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        base_ref: OptionalNullable<String>,
        comments: Vec<ReviewAttachmentComment>,
    },
    #[serde(rename = "uploaded_file")]
    UploadedFile {
        id: String,
        file_name: String,
        mime_type: String,
        size: u64,
        path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        role: Option<UploadedFileRole>,
    },
}

/// The text-only subset returned by `agent.fork_context.response`. Decode
/// through the normal attachment parser to share its contextKind transform.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    try_from = "AgentAttachment",
    tag = "type",
    rename = "text",
    rename_all = "camelCase"
)]
pub struct TextAttachment {
    pub mime_type: TextMime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_kind: Option<ChatHistoryContextKind>,
    #[serde(skip_serializing_if = "OptionalNullable::is_missing")]
    pub title: OptionalNullable<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_resource: Option<ExternalResourceAttachmentMetadata>,
}

impl TryFrom<AgentAttachment> for TextAttachment {
    type Error = &'static str;

    fn try_from(attachment: AgentAttachment) -> Result<Self, Self::Error> {
        match attachment {
            AgentAttachment::Text {
                mime_type,
                context_kind,
                title,
                text,
                external_resource,
            } => Ok(Self {
                mime_type,
                context_kind,
                title,
                text,
                external_resource,
            }),
            _ => Err("expected a text attachment"),
        }
    }
}

impl From<TextAttachment> for AgentAttachment {
    fn from(attachment: TextAttachment) -> Self {
        Self::Text {
            mime_type: attachment.mime_type,
            context_kind: attachment.context_kind,
            title: attachment.title,
            text: attachment.text,
            external_resource: attachment.external_resource,
        }
    }
}

fn default_forge() -> String {
    "github".to_owned()
}

macro_rules! literal_string {
    ($name:ident, $value:literal) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name;
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str($value)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                if value == $value {
                    Ok(Self)
                } else {
                    Err(serde::de::Error::custom(concat!("expected ", $value)))
                }
            }
        }
    };
}

literal_string!(
    ForgeChangeRequestMime,
    "application/paseo-forge-change-request"
);
literal_string!(ForgeIssueMime, "application/paseo-forge-issue");
literal_string!(GitHubPrMime, "application/github-pr");
literal_string!(GitHubIssueMime, "application/github-issue");
literal_string!(TextMime, "text/plain");
literal_string!(ReviewMime, "application/paseo-review");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalResourceAttachmentMetadata {
    pub provider: String,
    pub provider_label: String,
    pub resource_type: String,
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    Uncommitted,
    Base,
    All,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewAttachmentComment {
    pub file_path: String,
    pub side: ReviewCommentSide,
    pub line_number: u64,
    pub body: String,
    pub context: ReviewAttachmentContext,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewCommentSide {
    Old,
    New,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewAttachmentContext {
    pub hunk_header: String,
    pub target_line: ReviewAttachmentContextLine,
    pub lines: Vec<ReviewAttachmentContextLine>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewAttachmentContextLine {
    pub old_line_number: RequiredNullable<u64>,
    pub new_line_number: RequiredNullable<u64>,
    #[serde(rename = "type")]
    pub kind: ReviewAttachmentContextLineType,
    pub content: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewAttachmentContextLineType {
    Add,
    Remove,
    Context,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadedFileRole {
    Image,
}

/// `AgentAttachmentsSchema` normalizes any non-array input to an empty array and
/// drops invalid/unknown array elements. Presence is preserved by the request field:
/// explicit null or a non-array value means present-but-empty, while omission stays absent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NormalizedAttachments(pub Vec<AgentAttachment>);

impl Serialize for NormalizedAttachments {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl NormalizedAttachments {
    pub fn from_wire_value(value: Value) -> Self {
        let Value::Array(items) = value else {
            return Self(Vec::new());
        };
        Self(
            items
                .into_iter()
                .filter_map(|item| serde_json::from_value::<AgentAttachment>(item).ok())
                .collect(),
        )
    }
}

pub fn deserialize_normalized_attachments<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NormalizedAttachments>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(Some(NormalizedAttachments::from_wire_value(value)))
}

/// An inline image (`{data, mimeType}`; `data` is base64 without a data-URL prefix).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum McpServerConfig {
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        args: Option<Vec<String>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        env: Option<BTreeMap<String, String>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        always_load: Option<bool>,
    },
    #[serde(rename = "http")]
    Http {
        url: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        headers: Option<BTreeMap<String, String>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        always_load: Option<bool>,
    },
    #[serde(rename = "sse")]
    Sse {
        url: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        headers: Option<BTreeMap<String, String>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        always_load: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolServer {
    Native,
    Mcp(TrimmedNonEmptyString),
}

impl ToolServer {
    /// Native tools have no server. MCP server names are always nonempty.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Native => "",
            Self::Mcp(server) => server.as_str(),
        }
    }
}

/// Keep the server and tool fields available to MCP callers while preserving
/// the distinction between native names and MCP references on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRef {
    pub server: ToolServer,
    pub tool: TrimmedNonEmptyString,
}

impl Serialize for ToolRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        match &self.server {
            ToolServer::Native => {
                let mut item = serializer.serialize_struct("NativeToolRef", 2)?;
                item.serialize_field("kind", "tool")?;
                item.serialize_field("name", &self.tool)?;
                item.end()
            }
            ToolServer::Mcp(server) => {
                let mut item = serializer.serialize_struct("McpToolRef", 3)?;
                item.serialize_field("kind", "mcp")?;
                item.serialize_field("server", server)?;
                item.serialize_field("tool", &self.tool)?;
                item.end()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UnmatchedToolPolicy {
    Ask,
    Deny,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolPolicy {
    pub preapproved: Vec<ToolRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unmatched: Option<UnmatchedToolPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_message: Option<String>,
}

impl<'de> Deserialize<'de> for ToolPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected a tool policy object"));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ToolPolicyObject {
            #[serde(deserialize_with = "deserialize_preapproved")]
            preapproved: Vec<ToolRef>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            unmatched: Option<UnmatchedToolPolicy>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            deny_message: Option<String>,
        }

        let wire =
            serde_json::from_value::<ToolPolicyObject>(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            preapproved: wire.preapproved,
            unmatched: wire.unmatched,
            deny_message: wire.deny_message,
        })
    }
}

fn deserialize_preapproved<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ToolRef>, D::Error> {
    use serde::de::Error;
    let values = Vec::<Value>::deserialize(deserializer)?;
    let mut output = Vec::new();
    for value in values {
        let (server, key) = match value.get("kind").and_then(Value::as_str) {
            Some("mcp") => (
                ToolServer::Mcp(
                    TrimmedNonEmptyString::deserialize(&value["server"])
                        .map_err(D::Error::custom)?,
                ),
                "tool",
            ),
            Some("tool") => (ToolServer::Native, "name"),
            Some(_) => continue, // Preserve forward compatibility with unknown variants.
            None => {
                return Err(D::Error::custom(
                    "expected a tool reference object with a kind",
                ));
            }
        };
        output.push(ToolRef {
            server,
            tool: TrimmedNonEmptyString::deserialize(&value[key]).map_err(D::Error::custom)?,
        });
    }
    Ok(output)
}

#[cfg(test)]
mod tool_policy_tests {
    use super::ToolPolicy;
    use serde_json::json;

    #[test]
    fn tool_policy_round_trips_mcp_and_mixed_references() {
        let mcp = json!({"kind":"mcp","server":"repo","tool":"list"});
        for wire in [
            json!({"preapproved":[mcp]}),
            json!({"preapproved":[],"unmatched":"ask"}),
            json!({"preapproved":[{"kind":"tool","name":"Read"},mcp,{"kind":"tool","name":"Edit"}],"unmatched":"deny","denyMessage":" blocked "}),
        ] {
            let policy: ToolPolicy = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(policy).unwrap(), wire);
        }
    }

    #[test]
    fn tool_policy_validates_native_names_and_optional_fields() {
        let policy: ToolPolicy =
            serde_json::from_value(json!({"preapproved":[{"kind":"tool","name":" Read "}]}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(policy).unwrap()["preapproved"][0]["name"],
            "Read"
        );
        for wire in [
            json!({"preapproved":[{"kind":"tool","name":" "}]}),
            json!({"preapproved":[{"kind":"tool"}]}),
            json!({"preapproved":[],"unmatched":"allow"}),
            json!({"preapproved":[],"unmatched":null}),
            json!({"preapproved":[],"denyMessage":null}),
            json!({"preapproved":[],"denyMessage":1}),
        ] {
            assert!(serde_json::from_value::<ToolPolicy>(wire).is_err());
        }
    }
}

#[cfg(test)]
mod timeline_mcp_tests {
    use super::AgentTimelineItem;
    use serde_json::json;

    #[test]
    fn timeline_tool_call_round_trips_mcp_identity() {
        let wire = json!({
            "type":"tool_call","callId":"c","name":"mcp__team__wiki__read",
            "mcp":{"server":"team__wiki","tool":"read"},
            "detail":{"type":"unknown","input":null,"output":null},
            "status":"completed","error":null
        });
        let item: AgentTimelineItem = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&item).unwrap(), wire);

        let mut omitted = wire;
        omitted.as_object_mut().unwrap().remove("mcp");
        let item: AgentTimelineItem = serde_json::from_value(omitted.clone()).unwrap();
        assert!(matches!(
            item,
            AgentTimelineItem::ToolCall { mcp: None, .. }
        ));
        assert_eq!(serde_json::to_value(&item).unwrap(), omitted);

        let null = json!({
            "type":"tool_call","callId":"c","name":"x","mcp":null,
            "detail":{"type":"unknown","input":null,"output":null},
            "status":"completed","error":null
        });
        assert!(serde_json::from_value::<AgentTimelineItem>(null).is_err());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionConfig {
    pub provider: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub feature_values: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub title: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_options: Option<ProviderOptions>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_policy: Option<ToolPolicy>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub system_prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp_servers: Option<BTreeMap<String, McpServerConfig>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChangeRequestCheckoutSource {
    pub kind: ChangeRequestKind,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub forge: Option<String>,
    pub number: u64,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_path: Option<String>,
}

literal_string!(ChangeRequestKindLiteral, "change_request");
pub type ChangeRequestKind = ChangeRequestKindLiteral;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitSetupOptions {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_branch: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub create_new_branch: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_branch_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub create_worktree: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_slug: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub ref_name: Option<NonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub action: Option<WorktreeAction>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub checkout_source: Option<ChangeRequestCheckoutSource>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub github_pr_number: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeAction {
    BranchOff,
    Checkout,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum CreateAgentWorktreeTarget {
    #[serde(rename = "branch-off")]
    BranchOff {
        new_branch: NonEmptyString,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        base: Option<NonEmptyString>,
    },
    #[serde(rename = "checkout-branch")]
    CheckoutBranch { branch: NonEmptyString },
    #[serde(rename = "checkout-pr")]
    CheckoutPr { pr_number: u64 },
}

/// Shared fields of `create_agent_request` and `agent.create.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCreateFields {
    pub config: AgentSessionConfig,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub caller_agent_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub initial_prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_message_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<Vec<ImageAttachment>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_archive: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<bool>,
    /// The daemon's own: the agent does not become a child of `caller_agent_id`.
    #[serde(skip)]
    pub detached: bool,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCreateRequest {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub idempotency_key: Option<String>,
    #[serde(flatten)]
    pub fields: AgentCreateFields,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub git: Option<GitSetupOptions>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree: Option<CreateAgentWorktreeTarget>,
    #[serde(
        default,
        deserialize_with = "deserialize_exact_attachments",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<Vec<AgentAttachment>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<UuidString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<bool>,
    pub request_id: String,
}

fn deserialize_exact_attachments<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<AgentAttachment>>, D::Error> {
    crate::json::deserialize_optional_skipping_variant_array(
        deserializer,
        "type",
        &[
            "forge_change_request",
            "forge_issue",
            "github_pr",
            "github_issue",
            "text",
            "review",
            "uploaded_file",
        ],
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SendAgentMessageRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    pub text: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_agent_id: Option<NonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_agent_server_id: Option<NonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_mode: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_turn_behavior: Option<AgentActiveTurnBehavior>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<Vec<ImageAttachment>>,
    #[serde(
        default,
        deserialize_with = "deserialize_normalized_attachments",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<NormalizedAttachments>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentDirectoryFilter {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub query: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_keys: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub statuses: Option<Vec<AgentStatus>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_archived: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_only: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_subagents: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub requires_attention: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_background: Option<bool>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentSortKey {
    StatusPriority,
    CreatedAt,
    UpdatedAt,
    ArchivedAt,
    Title,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentSort {
    pub key: AgentSortKey,
    pub direction: SortDirection,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PageRequest {
    pub limit: crate::validated::PageLimit,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<NonEmptyString>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeRequest {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySyncRequest {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub generation: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub after_seq: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentListOrder {
    UpdatedAt,
    Attention,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentHistoryRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub filter: Option<AgentDirectoryFilter>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub search: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort: Option<Vec<AgentSort>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<PageRequest>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentsRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<ActiveScope>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_background: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub filter: Option<AgentDirectoryFilter>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub order: Option<AgentListOrder>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort: Option<Vec<AgentSort>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<PageRequest>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<SubscribeRequest>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<DirectorySyncRequest>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActiveScope {
    Active,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SendAgentMessageResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub accepted: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_status: Option<QueuedDeliveryStatus>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_turn_behavior: Option<AgentActiveTurnBehavior>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub guidance: Option<String>,
    pub error: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueuedDeliveryStatus {
    Queued,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentDeletedPayload {
    pub request_id: String,
    pub agent_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMetadataUpdateRequest {
    pub request_id: String,
    pub agent_id: String,
    pub patch: EntityMetadata,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMetadataUpdateResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub accepted: bool,
    pub metadata: RequiredNullable<EntityMetadata>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentArchivedPayload {
    pub request_id: String,
    pub agent_id: String,
    pub archived_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActionAck {
    pub request_id: String,
    pub agent_id: String,
    pub accepted: bool,
    pub error: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub notice: OptionalNullable<AgentProviderNotice>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AgentProviderNotice {
    #[serde(rename = "info")]
    Info { message: String },
    #[serde(rename = "warning")]
    Warning { message: String },
    #[serde(rename = "error")]
    Error { message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CancelAgentResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub agent: RequiredNullable<Box<AgentSnapshot>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentResponsePayload {
    pub request_id: String,
    pub agent: RequiredNullable<Box<AgentSnapshot>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub project: OptionalNullable<crate::workspace::ProjectPlacement>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentSearchMatchField {
    Workspace,
    Title,
    Branch,
    Project,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct AgentSearchMatchRange {
    pub start: u64,
    pub length: crate::validated::PositiveU64,
}

impl<'de> Deserialize<'de> for AgentSearchMatchRange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent search match range object",
            ));
        }

        #[derive(Deserialize)]
        struct AgentSearchMatchRangeObject {
            #[serde(deserialize_with = "deserialize_nonnegative_js_safe_u64")]
            start: u64,
            length: crate::validated::PositiveU64,
        }

        let wire = serde_json::from_value::<AgentSearchMatchRangeObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            start: wire.start,
            length: wire.length,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AgentSearchMatch {
    pub field: AgentSearchMatchField,
    pub ranges: Vec<AgentSearchMatchRange>,
}

impl<'de> Deserialize<'de> for AgentSearchMatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected an agent search match object",
            ));
        }

        #[derive(Deserialize)]
        struct AgentSearchMatchObject {
            field: AgentSearchMatchField,
            ranges: Vec<AgentSearchMatchRange>,
        }

        let wire = serde_json::from_value::<AgentSearchMatchObject>(value)
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            field: wire.field,
            ranges: wire.ranges,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentDirectoryResponseEntry {
    pub agent: AgentSnapshot,
    /// Null for an agent of a workspace without a project.
    pub project: RequiredNullable<crate::workspace::ProjectPlacement>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub search_score: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub search_matches: Option<Vec<AgentSearchMatch>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync_seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PageInfo {
    pub next_cursor: RequiredNullable<String>,
    pub prev_cursor: RequiredNullable<String>,
    pub has_more: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_count: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPageInfo {
    pub next_cursor: RequiredNullable<String>,
    pub prev_cursor: RequiredNullable<String>,
    pub has_more: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_count: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySyncRemoval {
    pub id: String,
    pub seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySyncMetadata {
    pub generation: String,
    pub head_seq: u64,
    pub mode: DirectorySyncMode,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<DirectorySyncReason>,
    pub removals: Vec<DirectorySyncRemoval>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectorySyncMode {
    Snapshot,
    Changes,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectorySyncReason {
    NoCursor,
    GenerationChanged,
    CursorExpired,
    ChangesTooLarge,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentHistoryResponsePayload {
    pub request_id: String,
    pub entries: Vec<AgentDirectoryResponseEntry>,
    pub page_info: AgentPageInfo,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub search_truncated: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentsResponsePayload {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub subscription_id: OptionalNullable<String>,
    pub entries: Vec<AgentDirectoryResponseEntry>,
    pub page_info: AgentPageInfo,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<DirectorySyncMetadata>,
}

// Keep the public Option fields while requiring an explicit value or null.
fn deserialize_nullable_string<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    RequiredNullable::<String>::deserialize(d).map(RequiredNullable::into_option)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderSubagentStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSubagentDescriptor {
    pub id: String,
    pub parent_agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
    pub provider: String,
    #[serde(deserialize_with = "deserialize_nullable_string")]
    pub title: Option<String>,
    #[serde(deserialize_with = "deserialize_nullable_string")]
    pub description: Option<String>,
    pub status: ProviderSubagentStatus,
    pub created_at: String,
    pub updated_at: String,
    #[serde(deserialize_with = "deserialize_nullable_string")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackgroundWorkItem {
    pub id: String,
    pub kind: String,
    #[serde(deserialize_with = "deserialize_nullable_string")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<String>,
    pub started_at: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub can_stop: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSubagentListResponsePayload {
    pub request_id: String,
    pub parent_agent_id: String,
    pub subagents: Vec<ProviderSubagentDescriptor>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderSubagentTimelineProjection {
    Projected,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSubagentTimelineRow {
    pub item: AgentTimelineItem,
    pub timestamp: String,
    pub seq: u64,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub seq_start: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub seq_end: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_seq_ranges: Option<Vec<AgentTimelineSeqRange>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSubagentTimelineResponsePayload {
    pub request_id: String,
    pub parent_agent_id: String,
    pub subagent_id: String,
    pub provider: RequiredNullable<String>,
    pub direction: AgentTimelineDirection,
    pub epoch: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub projection: Option<ProviderSubagentTimelineProjection>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub start_cursor: OptionalNullable<AgentTimelineCursor>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub end_cursor: OptionalNullable<AgentTimelineCursor>,
    pub reset: bool,
    pub stale_cursor: bool,
    pub gap: bool,
    pub window: AgentTimelineWindow,
    pub has_older: bool,
    pub has_newer: bool,
    pub rows: Vec<ProviderSubagentTimelineRow>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackgroundWorkListResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub items: Vec<AgentBackgroundWorkItem>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackgroundWorkStopResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub item_id: String,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackgroundWorkUpdatePayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub items: Vec<AgentBackgroundWorkItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ProviderSubagentUpdatePayload {
    Upsert {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        subagent: ProviderSubagentDescriptor,
    },
    Timeline {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        parent_agent_id: String,
        subagent_id: String,
        provider: String,
        item: AgentTimelineItem,
        timestamp: String,
        seq: u64,
        epoch: String,
    },
    Remove {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        parent_agent_id: String,
        subagent_id: String,
    },
}
