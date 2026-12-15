//! Schedule records and session RPCs.
use crate::{OptionalNullable, RequiredNullable, json::JsonObject};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScheduleStatus {
    Active,
    Paused,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScheduleRunStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScheduleIsolation {
    Local,
    Worktree,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "kebab-case"
)]
pub enum ScheduleCadence {
    Every {
        every_ms: u64,
    },
    Cron {
        expression: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "kebab-case"
)]
pub enum ScheduleTarget {
    Agent { agent_id: String },
    NewAgent { config: Box<ScheduleNewAgentConfig> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "kebab-case"
)]
pub enum ScheduleCreateTarget {
    Agent {
        agent_id: String,
    },
    NewAgent {
        config: Box<ScheduleNewAgentConfig>,
    },
    #[serde(rename = "self")]
    SelfAgent {
        agent_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleNewAgentConfig {
    pub provider: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_option_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_on_finish: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<ScheduleIsolation>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub title: OptionalNullable<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature_values: Option<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<JsonObject>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleNewAgentConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub model: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub mode_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_on_finish: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<ScheduleIsolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRun {
    pub id: String,
    pub scheduled_for: String,
    pub started_at: String,
    pub ended_at: RequiredNullable<String>,
    pub status: ScheduleRunStatus,
    pub agent_id: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub workspace_id: OptionalNullable<String>,
    pub output: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSchedule {
    pub id: String,
    pub name: RequiredNullable<String>,
    pub prompt: String,
    pub cadence: ScheduleCadence,
    pub target: ScheduleTarget,
    pub status: ScheduleStatus,
    pub created_at: String,
    pub updated_at: String,
    pub next_run_at: RequiredNullable<String>,
    pub last_run_at: RequiredNullable<String>,
    pub paused_at: RequiredNullable<String>,
    pub expires_at: RequiredNullable<String>,
    pub max_runs: RequiredNullable<u64>,
    #[serde(flatten)]
    pub extra: JsonObject,
    pub runs: Vec<ScheduleRun>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSummary {
    pub id: String,
    pub name: RequiredNullable<String>,
    pub prompt: String,
    pub cadence: ScheduleCadence,
    pub target: ScheduleTarget,
    pub status: ScheduleStatus,
    pub created_at: String,
    pub updated_at: String,
    pub next_run_at: RequiredNullable<String>,
    pub last_run_at: RequiredNullable<String>,
    pub paused_at: RequiredNullable<String>,
    pub expires_at: RequiredNullable<String>,
    pub max_runs: RequiredNullable<u64>,
    #[serde(flatten)]
    pub extra: JsonObject,
}

impl From<StoredSchedule> for ScheduleSummary {
    fn from(record: StoredSchedule) -> Self {
        Self {
            id: record.id,
            name: record.name,
            prompt: record.prompt,
            cadence: record.cadence,
            target: record.target,
            status: record.status,
            created_at: record.created_at,
            updated_at: record.updated_at,
            next_run_at: record.next_run_at,
            last_run_at: record.last_run_at,
            paused_at: record.paused_at,
            expires_at: record.expires_at,
            max_runs: record.max_runs,
            extra: record.extra,
        }
    }
}
impl StoredSchedule {
    pub fn summary(&self) -> ScheduleSummary {
        ScheduleSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            prompt: self.prompt.clone(),
            cadence: self.cadence.clone(),
            target: self.target.clone(),
            status: self.status.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            next_run_at: self.next_run_at.clone(),
            last_run_at: self.last_run_at.clone(),
            paused_at: self.paused_at.clone(),
            expires_at: self.expires_at.clone(),
            max_runs: self.max_runs.clone(),
            extra: self.extra.clone(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleListRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleListResponsePayload {
    pub request_id: String,
    pub schedules: Vec<ScheduleSummary>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleCreateRequestPayload {
    pub request_id: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub cadence: ScheduleCadence,
    pub target: ScheduleCreateTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_on_create: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleCreateResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<ScheduleSummary>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInspectRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInspectResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<StoredSchedule>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleLogsRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleLogsResponsePayload {
    pub request_id: String,
    pub runs: Vec<ScheduleRun>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulePauseRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulePauseResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<ScheduleSummary>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleResumeRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleResumeResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<ScheduleSummary>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleDeleteRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleDeleteResponsePayload {
    pub request_id: String,
    pub schedule_id: String,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunOnceRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunOnceResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<StoredSchedule>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleUpdateRequestPayload {
    pub request_id: String,
    pub schedule_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub name: OptionalNullable<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cadence: Option<ScheduleCadence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_agent_config: Option<ScheduleNewAgentConfigPatch>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub max_runs: OptionalNullable<u64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub expires_at: OptionalNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleUpdateResponsePayload {
    pub request_id: String,
    pub schedule: RequiredNullable<StoredSchedule>,
    pub error: RequiredNullable<String>,
}
