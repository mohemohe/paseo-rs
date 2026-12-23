//! Workspace wire types for the native MVP subset.

use crate::agent::{
    AgentCreateFields, AgentSnapshot, ChangeRequestCheckoutSource, DirectorySyncMetadata,
    DirectorySyncMode, DirectorySyncRequest, EntityMetadata, PageInfo, SortDirection,
    SubscribeRequest, WorktreeAction,
};
use crate::forge::WorkspaceGitHubRuntime;
use crate::json::{OptionalNullable, RequiredNullable};
use crate::validated::{NonEmptyString, PageLimit, UuidString, WorkspaceId};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

fn opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    crate::json::deserialize_optional_nonnull(deserializer)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    NeedsInput,
    Failed,
    Running,
    /// No turn runs, but an agent waits on work it started.
    Waiting,
    Attention,
    Done,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Git,
    NonGit,
    Directory,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    Directory,
    LocalCheckout,
    Checkout,
    Worktree,
}

/// Normalized project checkout shape. The three upstream union branches share
/// this serialized shape; deserialization validates the conditional invariants
/// that distinguish non-git, ordinary git, and Paseo-owned-worktree placements.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCheckoutLite {
    pub cwd: String,
    pub is_git: bool,
    pub current_branch: RequiredNullable<String>,
    pub remote_url: RequiredNullable<String>,
    pub worktree_root: RequiredNullable<String>,
    pub is_paseo_owned_worktree: bool,
    pub main_repo_root: RequiredNullable<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectCheckoutLiteWire {
    cwd: String,
    is_git: bool,
    current_branch: RequiredNullable<String>,
    remote_url: RequiredNullable<String>,
    #[serde(default)]
    worktree_root: OptionalNullable<String>,
    is_paseo_owned_worktree: bool,
    #[serde(default)]
    main_repo_root: OptionalNullable<String>,
}

impl<'de> Deserialize<'de> for ProjectCheckoutLite {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "expected a project checkout object",
            ));
        }
        let wire = serde_json::from_value::<ProjectCheckoutLiteWire>(value)
            .map_err(serde::de::Error::custom)?;
        let error = |message: &'static str| -> D::Error { serde::de::Error::custom(message) };
        if !wire.is_git {
            if wire.main_repo_root.is_missing() {
                return Err(error(
                    "non-git project checkouts require explicit null mainRepoRoot",
                ));
            }
            if wire.is_paseo_owned_worktree
                || !wire.current_branch.is_null()
                || !wire.remote_url.is_null()
                || !wire.main_repo_root.is_null()
                || matches!(wire.worktree_root, OptionalNullable::Value(_))
            {
                return Err(error("invalid non-git project checkout"));
            }
            return Ok(Self {
                cwd: wire.cwd,
                is_git: false,
                current_branch: RequiredNullable::null(),
                remote_url: RequiredNullable::null(),
                worktree_root: RequiredNullable::null(),
                is_paseo_owned_worktree: false,
                main_repo_root: RequiredNullable::null(),
            });
        }
        let root = match wire.worktree_root {
            OptionalNullable::Value(root) => root,
            OptionalNullable::Missing => wire.cwd.clone(),
            OptionalNullable::Null => {
                return Err(error(
                    "git checkout worktreeRoot must be a string when present",
                ));
            }
        };
        let main_repo_root = if wire.is_paseo_owned_worktree {
            match wire.main_repo_root {
                OptionalNullable::Value(root) => RequiredNullable::value(root),
                OptionalNullable::Missing | OptionalNullable::Null => {
                    return Err(error("Paseo-owned worktrees require a string mainRepoRoot"));
                }
            }
        } else {
            match wire.main_repo_root {
                OptionalNullable::Value(root) => RequiredNullable::value(root),
                OptionalNullable::Missing | OptionalNullable::Null => RequiredNullable::null(),
            }
        };
        Ok(Self {
            cwd: wire.cwd,
            is_git: true,
            current_branch: wire.current_branch,
            remote_url: wire.remote_url,
            worktree_root: RequiredNullable::value(root),
            is_paseo_owned_worktree: wire.is_paseo_owned_worktree,
            main_repo_root,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPlacement {
    pub project_key: String,
    pub project_name: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub workspace_name: OptionalNullable<String>,
    pub checkout: ProjectCheckoutLite,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceScriptLifecycle {
    Running,
    Stopped,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceScriptHealth {
    Healthy,
    Unhealthy,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceScriptType {
    Script,
    Service,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScript {
    pub script_name: String,
    #[serde(rename = "type", default = "default_script_type")]
    pub kind: WorkspaceScriptType,
    pub hostname: String,
    pub port: RequiredNullable<u64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub local_proxy_url: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub public_proxy_url: OptionalNullable<String>,
    pub proxy_url: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub tunnel: OptionalNullable<Value>,
    pub lifecycle: WorkspaceScriptLifecycle,
    pub health: RequiredNullable<WorkspaceScriptHealth>,
    pub exit_code: Option<f64>,
    pub terminal_id: Option<String>,
}

fn default_script_type() -> WorkspaceScriptType {
    WorkspaceScriptType::Service
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AheadBehind {
    pub ahead: f64,
    pub behind: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitRuntime {
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub current_branch: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub remote_url: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_paseo_owned_worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub is_dirty: OptionalNullable<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub ahead_behind: OptionalNullable<AheadBehind>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub ahead_of_origin: OptionalNullable<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub behind_of_origin: OptionalNullable<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiffStat {
    pub additions: f64,
    pub deletions: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ForgeWeb {
    pub host: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub reference_repository: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDescriptor {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_workspace_id: Option<String>,
    pub id: String,
    /// Null for a workspace without a project, along with the other project fields.
    pub project_id: RequiredNullable<String>,
    pub project_display_name: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub project_custom_name: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub project_custom_icon_revision: OptionalNullable<String>,
    pub project_root_path: RequiredNullable<String>,
    pub workspace_directory: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub setup_status: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_slug: Option<String>,
    pub project_kind: RequiredNullable<ProjectKind>,
    pub workspace_kind: WorkspaceKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub title: OptionalNullable<String>,
    /// `gitRuntime.currentBranch` when a live git snapshot exists, else the
    /// persisted branch.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub branch: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub base_branch: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub pinned_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub labels: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<bool>,
    pub archiving_at: Option<String>,
    pub status: WorkspaceStatus,
    /// The sum of `waitingOn` over the non-background agents. Older daemons omit it.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub waiting_on: Option<u64>,
    /// The active heartbeats on the non-background agents. Older daemons omit it.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub heartbeat_count: Option<u64>,
    pub status_entered_at: Option<String>,
    pub activity_at: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub last_user_message_at: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub diff_stat: OptionalNullable<DiffStat>,
    #[serde(default)]
    pub scripts: Vec<WorkspaceScript>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub git_runtime: OptionalNullable<WorkspaceGitRuntime>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub github_runtime: OptionalNullable<WorkspaceGitHubRuntime>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub forge: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub forge_web: Option<ForgeWeb>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project: Option<ProjectPlacement>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync_seq: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceDescriptorWire {
    #[serde(default, deserialize_with = "opt")]
    parent_workspace_id: Option<String>,
    id: String,
    project_id: RequiredNullable<String>,
    project_display_name: RequiredNullable<String>,
    #[serde(default)]
    project_custom_name: OptionalNullable<String>,
    #[serde(default)]
    project_custom_icon_revision: OptionalNullable<String>,
    project_root_path: RequiredNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    workspace_directory: Option<String>,
    #[serde(default)]
    setup_status: OptionalNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    worktree_slug: Option<String>,
    project_kind: RequiredNullable<ProjectKind>,
    workspace_kind: WorkspaceKind,
    name: String,
    #[serde(default)]
    title: OptionalNullable<String>,
    #[serde(default)]
    branch: OptionalNullable<String>,
    #[serde(default)]
    base_branch: OptionalNullable<String>,
    #[serde(default)]
    pinned_at: OptionalNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    labels: Option<Vec<String>>,
    #[serde(default, deserialize_with = "opt")]
    metadata: Option<EntityMetadata>,
    #[serde(default, deserialize_with = "opt")]
    internal: Option<bool>,
    #[serde(default, deserialize_with = "opt")]
    background: Option<bool>,
    #[serde(default)]
    archiving_at: Option<String>,
    status: WorkspaceStatus,
    #[serde(default, deserialize_with = "opt")]
    waiting_on: Option<u64>,
    #[serde(default, deserialize_with = "opt")]
    heartbeat_count: Option<u64>,
    #[serde(default)]
    status_entered_at: Option<String>,
    activity_at: RequiredNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    created_at: Option<String>,
    #[serde(default, deserialize_with = "opt")]
    updated_at: Option<String>,
    #[serde(default)]
    last_user_message_at: OptionalNullable<String>,
    #[serde(default)]
    diff_stat: OptionalNullable<DiffStat>,
    #[serde(default)]
    scripts: Vec<WorkspaceScript>,
    #[serde(default)]
    git_runtime: OptionalNullable<WorkspaceGitRuntime>,
    #[serde(default)]
    github_runtime: OptionalNullable<WorkspaceGitHubRuntime>,
    #[serde(default, deserialize_with = "opt")]
    forge: Option<String>,
    #[serde(default, deserialize_with = "opt")]
    forge_web: Option<ForgeWeb>,
    #[serde(default, deserialize_with = "opt")]
    project: Option<ProjectPlacement>,
    #[serde(default, deserialize_with = "opt")]
    sync_seq: Option<u64>,
}

impl<'de> Deserialize<'de> for WorkspaceDescriptor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = WorkspaceDescriptorWire::deserialize(deserializer)?;
        let workspace_directory = w
            .workspace_directory
            .or_else(|| w.project_root_path.0.clone())
            .unwrap_or_default();
        Ok(Self {
            parent_workspace_id: w.parent_workspace_id,
            id: w.id,
            project_id: w.project_id,
            project_display_name: w.project_display_name,
            project_custom_name: w.project_custom_name,
            project_custom_icon_revision: w.project_custom_icon_revision,
            project_root_path: w.project_root_path,
            workspace_directory,
            setup_status: w.setup_status,
            worktree_slug: w.worktree_slug,
            project_kind: w.project_kind,
            workspace_kind: w.workspace_kind,
            name: w.name,
            title: w.title,
            branch: w.branch,
            base_branch: w.base_branch,
            pinned_at: w.pinned_at,
            labels: w.labels,
            metadata: w.metadata,
            internal: w.internal,
            background: w.background,
            archiving_at: w.archiving_at,
            status: w.status,
            waiting_on: w.waiting_on,
            heartbeat_count: w.heartbeat_count,
            status_entered_at: w.status_entered_at,
            activity_at: w.activity_at,
            created_at: w.created_at,
            updated_at: w.updated_at,
            last_user_message_at: w.last_user_message_at,
            diff_stat: w.diff_stat,
            scripts: w.scripts,
            git_runtime: w.git_runtime,
            github_runtime: w.github_runtime,
            forge: w.forge,
            forge_web: w.forge_web,
            project: w.project,
            sync_seq: w.sync_seq,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FirstAgentContext {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::agent::deserialize_normalized_attachments",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<crate::agent::NormalizedAttachments>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInitialAgent {
    #[serde(flatten)]
    pub fields: AgentCreateFields,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<Vec<crate::agent::AgentAttachment>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<UuidString>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum WorkspaceCreateSource {
    #[serde(rename = "directory")]
    Directory {
        path: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        project_id: Option<String>,
    },
    /// The daemon creates `<PASEO_HOME>/workspaces/<workspaceId>` for it.
    #[serde(rename = "managed_directory")]
    ManagedDirectory {},
    #[serde(rename = "worktree")]
    Worktree {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        cwd: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        project_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        action: Option<WorktreeAction>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        ref_name: Option<NonEmptyString>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        base_branch: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        branch_name: Option<NonEmptyString>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        checkout_source: Option<ChangeRequestCheckoutSource>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        github_pr_number: Option<u64>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        worktree_slug: Option<String>,
    },
}

fn workspace_creation_key<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    required_creation_key(deserializer).map(Some)
}

fn required_creation_key<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    validate_creation_key(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

pub fn validate_creation_key(key: String) -> Result<String, String> {
    let key = crate::validated::MaxUtf16String::<512>::new(key)?;
    if key.as_str().is_empty() {
        return Err("idempotencyKey must not be empty".into());
    }
    Ok(key.into_string())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCreateRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent: Option<WorkspaceInitialAgent>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<bool>,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "workspace_creation_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub idempotency_key: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_agent_context: Option<FirstAgentContext>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub caller_agent_id: Option<String>,
    pub source: WorkspaceCreateSource,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CreationKind {
    Workspace,
    Agent,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CreationPhase {
    Accepted,
    WorkspaceReady,
    AgentReady,
    PromptStarted,
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CreationFailedStage {
    Workspace,
    Agent,
    Prompt,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreationSnapshot {
    pub kind: CreationKind,
    pub idempotency_key: String,
    pub revision: u64,
    pub phase: CreationPhase,
    pub workspace_id: RequiredNullable<String>,
    pub agent_id: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace: Option<Box<WorkspaceDescriptor>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent: Option<Box<AgentSnapshot>>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub setup_skipped_reason: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_code: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub failed_stage: Option<CreationFailedStage>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub outcome_unknown: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCreateResponsePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent: Option<Box<AgentSnapshot>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub creation: Option<CreationSnapshot>,
    pub workspace: RequiredNullable<Box<WorkspaceDescriptor>>,
    pub setup_terminal_id: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub setup_skipped_reason: Option<String>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_code: Option<String>,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCreateErrorCode {
    ExistsInWorktree,
    Locked,
    GitCheckoutFailed,
    WorktreeCreateFailed,
    ScriptFailed,
    AgentCreateFailed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSortKey {
    StatusPriority,
    ActivityAt,
    Name,
    ProjectId,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSort {
    pub key: WorkspaceSortKey,
    pub direction: SortDirection,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDirectoryFilter {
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
    pub query: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub id_prefix: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_internal: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_background: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspacePageRequest {
    pub limit: PageLimit,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<NonEmptyString>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FetchWorkspacesRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_background: Option<bool>,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub filter: Option<WorkspaceDirectoryFilter>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort: Option<Vec<WorkspaceSort>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<WorkspacePageRequest>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<SubscribeRequest>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<DirectorySyncRequest>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceProjectDescriptor {
    pub project_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_key: Option<String>,
    pub project_display_name: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub project_custom_name: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub project_custom_icon_revision: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_icon_revision: Option<String>,
    pub project_root_path: String,
    pub project_kind: ProjectKind,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync_seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchWorkspacesResponsePayload {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub subscription_id: OptionalNullable<String>,
    pub entries: Vec<WorkspaceDescriptor>,
    #[serde(default)]
    pub empty_projects: Vec<WorkspaceProjectDescriptor>,
    pub page_info: PageInfo,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<DirectorySyncMetadata>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum WorkspaceUpdateKind {
    #[serde(rename = "upsert")]
    Upsert {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        workspace: Box<WorkspaceDescriptor>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        id: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        empty_project: Option<Box<WorkspaceProjectDescriptor>>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        removed_project_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTitleSetResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub title: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

/// Preserve the caller's scalar or array form even for a single workspace.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WorkspaceIds {
    One(String),
    Many(Vec<String>),
}

impl From<&str> for WorkspaceIds {
    fn from(id: &str) -> Self {
        Self::One(id.to_owned())
    }
}

impl From<String> for WorkspaceIds {
    fn from(id: String) -> Self {
        Self::One(id)
    }
}

impl From<Vec<String>> for WorkspaceIds {
    fn from(ids: Vec<String>) -> Self {
        Self::Many(ids)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceClearAttentionResult {
    pub workspace_id: String,
    pub cleared_agent_ids: Vec<String>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceClearAttentionResponsePayload {
    pub request_id: String,
    pub workspace_id: WorkspaceIds,
    pub cleared_agent_ids: Vec<String>,
    pub results: Vec<WorkspaceClearAttentionResult>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMarkUnreadResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub marked_agent_id: RequiredNullable<String>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceLabelColor {
    Violet,
    Sky,
    Emerald,
    Orange,
    Pink,
    Indigo,
    Teal,
    Red,
    Amber,
    Blue,
}

/// Palette order from upstream `workspace-labels.ts`.
pub const WORKSPACE_LABEL_COLORS: [WorkspaceLabelColor; 10] = [
    WorkspaceLabelColor::Violet,
    WorkspaceLabelColor::Sky,
    WorkspaceLabelColor::Emerald,
    WorkspaceLabelColor::Orange,
    WorkspaceLabelColor::Pink,
    WorkspaceLabelColor::Indigo,
    WorkspaceLabelColor::Teal,
    WorkspaceLabelColor::Red,
    WorkspaceLabelColor::Amber,
    WorkspaceLabelColor::Blue,
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceLabelDefinition {
    pub name: String,
    pub color: WorkspaceLabelColor,
}

/// Equivalent to JavaScript's `name.replace(/\s+/g, " ").trim()`.
pub fn normalize_workspace_label_name(name: &str) -> String {
    name.split(crate::validated::is_javascript_trim_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn workspace_label_key(name: &str) -> String {
    normalize_workspace_label_name(name).to_lowercase()
}

/// Both fields are mandatory for a label cursor, unlike directory sync.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelSyncCursor {
    pub generation: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub after_seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceLabelSyncRemoval {
    pub name: String,
    #[serde(with = "label_sequence")]
    pub seq: u64,
}

// Journal entries start at one. Only a cursor or a head can be zero.
mod label_sequence {
    use serde::{Deserializer, Serializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let seq = crate::json::deserialize_nonnegative_js_safe_u64(deserializer)?;
        if seq == 0 {
            return Err(serde::de::Error::custom(
                "expected a positive label sequence",
            ));
        }
        Ok(seq)
    }

    pub fn serialize<S: Serializer>(seq: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        if *seq == 0 {
            return Err(serde::ser::Error::custom(
                "expected a positive label sequence",
            ));
        }
        crate::json::serialize_nonnegative_js_safe_u64(seq, serializer)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelSyncMetadata {
    pub mode: DirectorySyncMode,
    pub generation: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub head_seq: u64,
    pub removals: Vec<WorkspaceLabelSyncRemoval>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelListResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub labels: Vec<WorkspaceLabelDefinition>,
    pub sync: WorkspaceLabelSyncMetadata,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum WorkspaceLabelUpdateKind {
    Upsert {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        label: WorkspaceLabelDefinition,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        previous_name: Option<String>,
        generation: String,
        #[serde(with = "label_sequence")]
        seq: u64,
    },
    Remove {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        name: String,
        generation: String,
        #[serde(with = "label_sequence")]
        seq: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelAssignmentSetResponsePayload {
    pub request_id: String,
    pub label: WorkspaceLabelDefinition,
    pub workspace_labels: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveWorkspaceDirectoryLeftBehind {
    pub path: String,
    pub reason: String,
}

/// Something an archive would lose or interrupt.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceArchiveWarning {
    pub message: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub params: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugin: Option<WorkspaceArchiveWarningPlugin>,
}

/// The plugin a warning comes from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceArchiveWarningPlugin {
    pub id: String,
    pub name: String,
}

/// What archiving one of the inspected workspaces would lose.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArchiveInspection {
    pub workspace_id: String,
    pub warnings: Vec<WorkspaceArchiveWarning>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArchiveInspectResponsePayload {
    pub request_id: String,
    pub results: Vec<WorkspaceArchiveInspection>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRemoveBlockedWorkspace {
    pub workspace_id: String,
    pub warnings: Vec<WorkspaceArchiveWarning>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveWorkspaceResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub archived_at: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub removed_directory: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub directory_left_behind: Option<ArchiveWorkspaceDirectoryLeftBehind>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub canceled: Option<bool>,
    /// Why the host refused an archive without `force`. Nothing was changed.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub warnings: Option<Vec<WorkspaceArchiveWarning>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArchiveUndoResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub error: RequiredNullable<String>,
}

/// `workspace.pin.set.response` payload. A pinned workspace's `pinnedAt` is
/// also pushed through a `workspace_update` upsert.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePinSetResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub pinned_at: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

/// `project.list.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectListResponsePayload {
    pub request_id: String,
    pub projects: Vec<WorkspaceProjectDescriptor>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<DirectorySyncMetadata>,
}

/// `project.update` payload (session event `project.update`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum ProjectUpdatePayload {
    #[serde(rename = "upsert")]
    Upsert {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        project: Box<WorkspaceProjectDescriptor>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        project_id: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProjectIconSource {
    Automatic,
    Upload { data: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIcon {
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreationUpdatePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(flatten)]
    pub snapshot: CreationSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchWorkspaceRequest {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchWorkspaceResponsePayload {
    pub request_id: String,
    pub workspace: RequiredNullable<WorkspaceDescriptor>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMetadataUpdateRequest {
    pub request_id: String,
    pub workspace_id: String,
    pub patch: EntityMetadata,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMetadataUpdateResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub metadata: RequiredNullable<EntityMetadata>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelUpdateRequest {
    pub request_id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<WorkspaceLabelColor>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelUpdateResponsePayload {
    pub request_id: String,
    pub label: WorkspaceLabelDefinition,
    pub affected_workspace_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelDeleteRequest {
    pub request_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelDeleteResponsePayload {
    pub request_id: String,
    pub affected_workspace_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelDeleteInspectRequest {
    pub request_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLabelDeleteInspectResponsePayload {
    pub request_id: String,
    pub affected_workspace_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRenameRequest {
    pub request_id: String,
    pub project_id: String,
    pub custom_name: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRenameResponsePayload {
    pub request_id: String,
    pub project_id: String,
    pub accepted: bool,
    pub custom_name: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRemoveRequest {
    pub request_id: String,
    pub project_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub force: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRemoveResponsePayload {
    pub request_id: String,
    pub project_id: String,
    pub accepted: bool,
    #[serde(default)]
    pub removed_workspace_ids: Vec<String>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub blocked: Option<Vec<ProjectRemoveBlockedWorkspace>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconSetRequest {
    pub request_id: String,
    pub project_id: String,
    pub source: ProjectIconSource,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconSetResponsePayload {
    pub request_id: String,
    pub project_id: String,
    pub accepted: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconGetRequest {
    pub request_id: String,
    pub project_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconGetResponsePayload {
    pub request_id: String,
    pub project_id: String,
    pub icon: RequiredNullable<ProjectIcon>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconRequest {
    pub request_id: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIconResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub icon: RequiredNullable<ProjectIcon>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreationSubscribeRequest {
    pub request_id: String,
    pub kind: CreationKind,
    #[serde(deserialize_with = "required_creation_key")]
    pub idempotency_key: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreationSubscribeResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub snapshot: RequiredNullable<CreationSnapshot>,
    pub error: RequiredNullable<String>,
}

#[test]
fn creation_subscription_requires_one_to_512_utf16_units() {
    let parse = |key: &str| {
        serde_json::from_value::<CreationSubscribeRequest>(serde_json::json!({
            "requestId": "r", "kind": "workspace", "idempotencyKey": key
        }))
    };
    assert!(parse("").is_err());
    assert!(parse("x").is_ok());
    let max = "😀".repeat(256);
    assert_eq!(parse(&max).unwrap().idempotency_key, max);
    assert!(parse(&format!("{max}x")).is_err());
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceBaseBranchSetRequestPayload {
    pub workspace_id: String,
    pub base_ref: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceBaseBranchSetResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub base_ref: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}
