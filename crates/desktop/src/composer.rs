//! The composer's model: the agent controls (model, effort, permission mode and provider
//! toggles), the draft config of a new agent, attachments and what a send or a control change
//! does (upstream `composer/**`, `composer/agent-controls/**` and `attachments/**`).
//!
//! A control change on an existing agent is optimistic: the composer shows the new value at once
//! from an overlay, which a daemon refusal removes again with a visible error. A draft (the
//! "新しいエージェント" tab, or a workspace without agents) keeps its choices until the first
//! message creates the agent with them.

pub(crate) mod plugin;
mod profiles;
pub(crate) mod provider_switch;
pub(crate) mod queue;
mod resources;
pub mod search;

pub(crate) use profiles::{
    apply_profile, edit_profiles, merge_creation_options, profile_summary, update_profiles,
};
pub use resources::PluginAttachmentItem;
pub(crate) use resources::{attach_forge, attach_plugin, detach_plugin, plugin_items};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use paseo_plugin_ui::{HostCallError, PluginToast, ToastVariant};
pub use paseo_protocol::AgentActiveTurnBehavior as SendBehavior;
use paseo_protocol::{
    AgentAttachment, AgentConfigApply, EntityMetadata, NonEmptyString, OptionalNullable,
    ProjectPlacement, ProviderOptions, QueuedProviderSwitch, TextAttachment, WorkspaceCreateSource,
    WorktreeAction,
};
use rune::{ClipboardContent, Image, ImageCache, Pixels, Tx, Waker};

use crate::bridge::{BranchQuery, BranchReply, BridgeCommand};
use crate::composer::plugin::ChangeReply;
use crate::composer::provider_switch::SwitchEdits;
use crate::i18n::{Lang, tr, trf};
use crate::provider_catalog_cache::Key as CatalogKey;
use crate::state::{
    ActiveTab, AgentSession, AgentStatus, ComposerDraftKey, MockOutgoingAction, ShellMenu, State,
    TimelineKind, VisibleError, WorkspaceTab, WorkspaceTabSlot, select_agent,
};

/// Upstream ja `composer.errors.failedToCreateAgent`.
pub(crate) const FAILED_TO_CREATE_AGENT: &str = "エージェントの作成に失敗しました";
/// Upstream ja `composer.errors.failedToSend`.
pub(crate) const FAILED_TO_SEND: &str = "メッセージの送信に失敗しました";

/// Default provider on a paseo-rs daemon.
pub const PROVIDER_CLAUDE: &str = "claude";
/// Upstream `attachments/upload-limit.ts`: 50 MB per file.
pub const MAX_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;
/// Picker formats, including images the daemon transcodes for Claude.
pub const IMAGE_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];
/// The attachment pill's thumbnail edge, in points.
pub(crate) const THUMBNAIL_POINTS: f32 = 48.0;
const THUMBNAIL_SCALE: f32 = 2.0;
/// How many prompt thumbnails stay decoded before those no timeline shows are dropped.
const MAX_MESSAGE_THUMBNAILS: usize = 64;
/// How long a failed message thumbnail is left alone before it is requested again.
const FAILED_THUMBNAIL_RETRY: Duration = Duration::from_secs(60);

/// The controls a live agent reports in its snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentConfig {
    /// The wire provider id.
    pub provider: String,
    pub cwd: String,
    pub project: Option<ForkProject>,
    /// Keep all provider values, including those with no corresponding toggle.
    pub options: ProviderOptions,
    pub model: Option<String>,
    /// `runtimeInfo.model`: what the running session reports, preferred over `model`.
    pub runtime_model: Option<String>,
    pub thinking_option_id: Option<String>,
    pub runtime_thinking_option_id: Option<String>,
    pub mode_id: Option<String>,
    pub modes: Vec<ModeChoice>,
    /// Toggle controls (`controls[]` of type `toggle`) with their values from `options`.
    pub toggles: Vec<ToggleControl>,
    pub usage: Option<ContextUsage>,
    /// What plugins attached to the agent.
    pub metadata: EntityMetadata,
    /// Boxed to keep the many events that carry a configuration small.
    pub session: Box<SessionReport>,
}

/// The source checkout, which may differ from both the project root and the agent's cwd.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ForkProject {
    pub id: String,
    pub name: String,
    pub checkout: String,
    pub is_git: bool,
    pub branch: Option<String>,
}

impl From<&ProjectPlacement> for ForkProject {
    fn from(project: &ProjectPlacement) -> Self {
        Self {
            id: project.project_key.clone(),
            name: project.project_name.clone(),
            checkout: project.checkout.cwd.trim().to_owned(),
            is_git: project.checkout.is_git,
            branch: project.checkout.current_branch.as_option().cloned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceIsolation {
    #[default]
    Directory,
    Worktree,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NewWorkspaceForm {
    pub project: ForkProject,
    pub isolation: WorkspaceIsolation,
    pub worktree: WorktreeChoices,
    /// What plugins attach to the created workspace.
    pub metadata: EntityMetadata,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorktreeChoices {
    pub checkout: bool,
    pub selected_ref: Option<String>,
    pub default_ref: Option<String>,
    pub pull_request: Option<(u64, Option<String>)>,
    pub branch_name: String,
}

#[derive(Default)]
pub(crate) struct BranchInputs {
    pub search: rune::TextEdit,
    pub name: rune::TextEdit,
    pub pr_tab: bool,
    pub prs: BranchReply<Vec<paseo_protocol::ForgeSearchItem>>,
    pr_pending: bool,
    pr_attachment: Option<u64>,
    pub suggestions: BranchReply<Vec<String>>,
    pub validation: BranchReply<()>,
    default_pending: Option<BranchReply<Option<String>>>,
    suggestions_pending: bool,
    validation_pending: bool,
    pub checkout: bool,
}

pub(crate) fn default_base_ref(
    status: &paseo_protocol::checkout::CheckoutStatusPayload,
) -> Option<String> {
    if let Some(base) = status.default_base_ref.as_value().filter(|s| !s.is_empty()) {
        return Some(base.clone());
    }
    let branch = status
        .current_branch
        .as_option()
        .filter(|s| !s.is_empty())?;
    Some(
        status
            .upstream_ref
            .as_value()
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("refs/heads/{branch}")),
    )
}

pub(crate) fn branch_label(name: &str) -> &str {
    if let Some(remote) = name.strip_prefix("refs/remotes/") {
        return remote.split_once('/').map_or(remote, |(_, branch)| branch);
    }
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

impl NewWorkspaceForm {
    /// The host makes a directory for the workspace.
    pub(crate) fn has_no_project(&self) -> bool {
        self.project.id.is_empty() && self.project.checkout.is_empty()
    }

    pub(crate) fn resolved_ref(&self) -> Option<String> {
        self.worktree
            .selected_ref
            .clone()
            .filter(|s| !s.is_empty())
            // A fork keeps the source agent's unpushed commits.
            .or_else(|| {
                self.project
                    .branch
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .map(|b| format!("refs/heads/{b}"))
            })
            .or_else(|| self.worktree.default_ref.clone())
    }

    pub(crate) fn ref_checked(&self, name: &str) -> bool {
        self.worktree.pull_request.is_none() && self.resolved_ref().as_deref() == Some(name)
    }

    pub(crate) fn into_source(self) -> WorkspaceCreateSource {
        if self.has_no_project() {
            return WorkspaceCreateSource::ManagedDirectory {};
        }
        let ref_name = self
            .resolved_ref()
            .and_then(|name| NonEmptyString::new(name).ok());
        let ForkProject { id, checkout, .. } = self.project;
        let project_id = (!id.is_empty() && !id.starts_with('/')).then_some(id);
        match self.isolation {
            WorkspaceIsolation::Directory => WorkspaceCreateSource::Directory {
                path: checkout,
                project_id,
            },
            WorkspaceIsolation::Worktree => {
                let choices = self.worktree;
                let branch_name = (!choices.checkout)
                    .then(|| NonEmptyString::new(choices.branch_name).ok())
                    .flatten();
                WorkspaceCreateSource::Worktree {
                    cwd: Some(checkout),
                    project_id,
                    action: if choices.checkout {
                        Some(WorktreeAction::Checkout)
                    } else if ref_name.is_some() || branch_name.is_some() {
                        Some(WorktreeAction::BranchOff)
                    } else {
                        None
                    },
                    ref_name,
                    base_branch: None,
                    branch_name,
                    github_pr_number: choices.pull_request.as_ref().map(|pr| pr.0),
                    checkout_source: choices.pull_request.map(|(number, project_path)| {
                        paseo_protocol::ChangeRequestCheckoutSource {
                            kind: paseo_protocol::ChangeRequestKindLiteral,
                            forge: Some("github".into()),
                            number,
                            project_path,
                        }
                    }),
                    worktree_slug: None,
                }
            }
        }
    }
}

/// Submission data for a seeded draft. Removing history keeps the destination and settings.
#[derive(Clone, PartialEq, Eq)]
pub struct ForkSetup {
    /// A fresh workspace uses this form too. Only an actual fork pins its source provider,
    /// even after the user removes the history attachment.
    pub from_agent: bool,
    /// The source agent's checkout status survives a fork in the same workspace.
    pub source_is_git: Option<bool>,
    pub provider: String,
    pub cwd: String,
    pub options: ProviderOptions,
    pub new_workspace: Option<NewWorkspaceForm>,
    pub history: Option<TextAttachment>,
}

impl std::fmt::Debug for ForkSetup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForkSetup")
            .field("provider", &self.provider)
            .field("new_workspace", &self.new_workspace.is_some())
            .field("has_history", &self.history.is_some())
            .finish_non_exhaustive()
    }
}

/// A permission mode (`AgentMode`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModeChoice {
    pub color_tier: Option<String>,
    pub is_unattended: Option<bool>,
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

impl ModeChoice {
    pub(crate) fn unattended(&self) -> bool {
        self.is_unattended
            .unwrap_or(self.color_tier.as_deref() == Some("dangerous"))
    }
}

/// A provider toggle control (`fast_mode`, `ultracode`) and its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToggleControl {
    pub key: String,
    pub label: String,
    pub tooltip: Option<String>,
    pub value: bool,
}

/// `lastUsage`'s context window figures, for the composer's ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub max_tokens: u64,
}

/// What a session reports besides its context window, for the ring's details.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionReport {
    /// The session cost in millionths of a US dollar.
    pub cost_micros: Option<u64>,
    /// `sessionMetrics`, as the provider or its plugin labels them.
    pub metrics: Vec<paseo_protocol::AgentMetric>,
    /// Changes when the agent runs under another account.
    pub usage_scope_key: Option<String>,
}

impl ContextUsage {
    /// The used share of the window, 0 to 1.
    pub fn fraction(&self) -> f32 {
        if self.max_tokens == 0 {
            return 0.0;
        }
        (self.used_tokens as f64 / self.max_tokens as f64).clamp(0.0, 1.0) as f32
    }
}

/// An effort (thinking) option of a model.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThinkingChoice {
    pub id: String,
    pub label: String,
}

/// A model of the providers snapshot.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelChoice {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub aliases: Vec<String>,
    pub is_default: bool,
    pub legacy: bool,
    pub thinking: Vec<ThinkingChoice>,
    pub default_thinking: Option<String>,
}

/// One provider's entry of the providers snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderCatalog {
    pub provider: String,
    /// The provider's display name (`label`), the model menu's group header.
    pub label: Option<String>,
    pub models: Vec<ModelChoice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown_models: Vec<String>,
    pub modes: Vec<ModeChoice>,
    pub default_mode: Option<String>,
    /// The daemon was still loading the provider (`status: "loading"`), as upstream's is
    /// right after it starts: its models come in a later snapshot, so the composer asks again.
    pub loading: bool,
    pub error: Option<String>,
    /// Mode discovery can fail independently of a usable model list.
    pub mode_error: Option<String>,
    // Preserve the v1 single-provider cache format. Only the stored first entry
    // carries the remaining providers, in snapshot order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) additional_providers: Vec<ProviderCatalog>,
}

/// One control change the composer asks the daemon for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigChange {
    /// `set_agent_model_request`; `None` is the provider's default.
    Model(Option<String>),
    /// `set_agent_thinking_request`.
    Thinking(Option<String>),
    /// `set_agent_mode_request`.
    Mode(String),
    /// `agent.config.apply.request` with `{options: {key: value}}`.
    Toggle { key: String, value: bool },
    /// `agent.config.apply.request` with several settings at once.
    Apply(Box<AgentConfigApply>),
    /// `agent.metadata.update.request`: a `null` removes its key.
    Metadata(EntityMetadata),
}

/// Where an image's bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSource {
    /// Pasted image bytes.
    Bytes(Arc<[u8]>),
    /// A picked or dropped image file as it was when it was attached: the file can move or
    /// change before the message is sent.
    File { name: String, bytes: Arc<[u8]> },
    /// An image file, read when it is needed.
    Path(PathBuf),
}

/// An image attachment, sent as `images[]` base64 like upstream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerImage {
    pub mime_type: String,
    pub source: ImageSource,
}

/// A file stored by `file.upload.request` (`uploaded_file`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadedFile {
    pub id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadStatus {
    Waiting,
    /// Attempt id. The pill keeps its original id across reconnects.
    Uploading(u64),
    Uploaded(UploadedFile),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceFileSelection {
    WholeFile,
    LineRange { start: u64, end: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum AttachmentKind {
    WorkspaceFile {
        path: String,
        selection: WorkspaceFileSelection,
    },
    /// Already in wire form, from a picker or a restored queue item.
    Restored {
        value: Box<AgentAttachment>,
        /// Local picker identity. The wire format only carries the source label.
        source_id: Option<String>,
        /// What a plugin's item said besides. The wire format has no place for it.
        subtitle: Option<String>,
    },
    Image(ComposerImage),
    /// A file uploaded at pick time (upstream's "ファイルをアップロード").
    File {
        path: PathBuf,
        status: UploadStatus,
    },
}

/// An attachment pill inside the composer box.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposerAttachment {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
    pub kind: AttachmentKind,
}

impl ComposerAttachment {
    fn workspace_file(id: u64, path: &str, selection: WorkspaceFileSelection) -> Self {
        let path = path.trim();
        let path = path.strip_prefix("./").unwrap_or(path);
        Self {
            id,
            name: path.rsplit('/').next().unwrap_or(path).into(),
            size: 0,
            mime_type: "text/plain".into(),
            kind: AttachmentKind::WorkspaceFile {
                path: path.into(),
                selection,
            },
        }
    }

    pub(crate) fn restored_image_path(&self) -> Option<&str> {
        let AttachmentKind::Restored { value, .. } = &self.kind else {
            return None;
        };
        match value.as_ref() {
            AgentAttachment::UploadedFile {
                role: Some(paseo_protocol::UploadedFileRole::Image),
                path,
                ..
            } => Some(path),
            _ => None,
        }
    }

    pub fn is_uploading(&self) -> bool {
        matches!(
            self.kind,
            AttachmentKind::File {
                status: UploadStatus::Waiting | UploadStatus::Uploading(_),
                ..
            }
        )
    }

    pub fn failed(&self) -> Option<&str> {
        match &self.kind {
            AttachmentKind::File {
                status: UploadStatus::Failed(message),
                ..
            } => Some(message),
            _ => None,
        }
    }
}

/// Shared only by the pending row and its bridge command. Each attempt (even a resend
/// with the same message id) starts pending and can leave that state just once.
#[derive(Clone, Default)]
pub struct SendDispatch {
    state: Arc<AtomicU8>,
    /// Integration tests can hold one lane between uploads without slowing other sends.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub pause_after_upload: Option<Arc<tokio::sync::Barrier>>,
}

impl SendDispatch {
    const PENDING: u8 = 0;
    const WITHDRAWN: u8 = 1;
    const DISPATCHED: u8 = 2;
    const FAILED: u8 = 3;

    fn claim(&self, outcome: u8) -> bool {
        self.state
            .compare_exchange(Self::PENDING, outcome, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    pub(crate) fn withdraw(&self) -> bool {
        self.claim(Self::WITHDRAWN)
    }

    pub(crate) fn withdrawn(&self) -> bool {
        self.state.load(Ordering::Relaxed) == Self::WITHDRAWN
    }

    pub(crate) fn try_dispatch(&self) -> bool {
        self.claim(Self::DISPATCHED)
    }

    /// A preparation error racing Stop is reported only if it won.
    pub(crate) fn fail(&self) -> bool {
        self.claim(Self::FAILED)
    }
}

impl PartialEq for SendDispatch {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

impl Eq for SendDispatch {}

/// A message for an existing agent (`send_agent_message_request`).
#[derive(Clone, PartialEq)]
pub struct OutgoingMessage {
    /// The composer send this message comes from, answered with
    /// `BridgeEvent::MessageSendFinished`; `None` for sends nothing waits on.
    pub send_id: Option<u64>,
    pub dispatch: SendDispatch,
    /// The client message id (`messageId`): a resend of a failed message reuses it, so the
    /// daemon answers from its receipt when the first send was delivered after all.
    pub message_id: String,
    pub agent_id: String,
    pub text: String,
    /// The provider the agent moves to with this message (`agent.provider.switch.request`).
    pub switch: Option<Box<QueuedProviderSwitch>>,
    pub behavior: SendBehavior,
    pub images: Vec<ComposerImage>,
    pub attachments: Vec<AgentAttachment>,
}

impl std::fmt::Debug for OutgoingMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OutgoingMessage")
            .field("send_id", &self.send_id)
            .field("message_id", &self.message_id)
            .field("agent_id", &self.agent_id)
            .field("text", &"<redacted>")
            .field(
                "switch",
                &self.switch.as_ref().map(|switch| &switch.provider),
            )
            .field("behavior", &self.behavior)
            .field("images", &self.images.len())
            .field("attachments", &self.attachments.len())
            .finish()
    }
}

/// A new agent from a draft composer (`agent.create.request`).
#[derive(Clone, PartialEq)]
pub struct NewAgentRequest {
    pub provider: String,
    pub workspace_id: String,
    /// The draft's composer key (`draft:N`), echoed back with the outcome.
    pub draft_id: String,
    /// The creation's id, the same for every attempt of one unchanged draft (upstream
    /// `draftCreationKey`): the `idempotencyKey` for a host with `creationLifecycle`, else the
    /// `agentId` the agent is created with, so the daemon never creates it twice.
    pub agent_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    pub system_prompt: Option<String>,
    pub options: ProviderOptions,
    pub metadata: EntityMetadata,
    pub prompt: String,
    pub images: Vec<ComposerImage>,
    pub attachments: Vec<AgentAttachment>,
}

impl std::fmt::Debug for NewAgentRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewAgentRequest")
            .field("workspace_id", &self.workspace_id)
            .field("draft_id", &self.draft_id)
            .field("agent_id", &self.agent_id)
            .field("model", &self.model)
            .field("mode_id", &self.mode_id)
            .field("thinking_option_id", &self.thinking_option_id)
            .field("option_count", &self.options.len())
            .field("prompt", &"<redacted>")
            .field("images", &self.images.len())
            .field("attachments", &self.attachments.len())
            .finish_non_exhaustive()
    }
}

/// The draft config a `provider.controls.list.request` is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftControlsQuery {
    pub provider: String,
    pub workspace_id: String,
    pub draft_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    pub options: ProviderOptions,
}

/// A provider notice a control change returned (`AgentProviderNotice`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderNotice {
    pub level: crate::timeline::NoticeLevel,
    pub message: String,
}

impl ProviderNotice {
    /// How long upstream's toast shows it (`showProviderNoticeToast`): a warning five seconds,
    /// an error 3.2 seconds (`toast.error`), anything else the toast default of 2.2 seconds.
    fn duration(&self) -> f64 {
        match self.level {
            crate::timeline::NoticeLevel::Warning => 5.0,
            crate::timeline::NoticeLevel::Error => 3.2,
            crate::timeline::NoticeLevel::Info => 2.2,
        }
    }
}

/// One per window. A new one also discards the frame-clock deadline of the one it replaces.
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub message: String,
    pub variant: ToastVariant,
    seconds: f64,
    shown_until: Option<f64>,
}

impl Toast {
    pub(crate) fn new(toast: PluginToast) -> Self {
        Self {
            message: toast.message,
            variant: toast.variant,
            seconds: toast.seconds,
            shown_until: None,
        }
    }

    fn of_provider(notice: ProviderNotice) -> Self {
        use crate::timeline::NoticeLevel;
        Self::new(PluginToast {
            seconds: notice.duration(),
            variant: match notice.level {
                NoticeLevel::Info => ToastVariant::Info,
                NoticeLevel::Warning => ToastVariant::Warning,
                NoticeLevel::Error => ToastVariant::Error,
            },
            message: notice.message,
        })
    }
}

/// Inline feedback for an agent's queue withdrawal.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposerNotice {
    pub agent_id: String,
    pub message: String,
    duration: f64,
    /// When it goes (the frame clock, seconds); set by the first poll that sees it.
    shown_until: Option<f64>,
}

/// A new agent's choices before it exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftConfig {
    pub provider: Option<String>,
    // Freeze preferences per draft so editing another tab cannot change this one.
    pub defaults: serde_json::Value,
    pub fork: Option<Box<ForkSetup>>,
    pub model: Option<String>,
    pub thinking_option_id: Option<String>,
    pub mode_id: Option<String>,
    pub profile_system_prompt: Option<String>,
    pub profile_options: serde_json::Map<String, serde_json::Value>,
    /// Toggle values the user set; the others keep their defaults.
    pub options: BTreeMap<String, bool>,
    /// Options a plugin set, whether the model has a control for them or not. A `null` goes back
    /// to the default.
    pub plugin_options: ProviderOptions,
    /// What plugins attach to the created agent.
    pub metadata: EntityMetadata,
    /// The toggle controls the draft's model offers.
    pub controls: Vec<ToggleControl>,
    /// The keys of its select controls, which only plugins set.
    pub select_controls: Vec<String>,
    /// The options the host resolved the draft's own to, and those it was asked with.
    pub resolved_options: Option<(ProviderOptions, ProviderOptions)>,
    /// The controls any model of the draft had so far.
    pub drawn_controls: BTreeSet<String>,
    /// The model the controls were asked for, once asked.
    pub controls_provider: Option<String>,
    pub controls_model: Option<Option<String>>,
    /// The provider options the controls were asked with, once asked.
    pub controls_options: Option<ProviderOptions>,
    /// The model `controls` were listed for: another model's controls are not shown or sent.
    pub controls_loaded: Option<Option<String>>,
}

/// Seed *before* activating the tab so its first controls query uses the source settings.
pub(crate) fn open_fork_draft(
    state: &mut State,
    workspace_id: &str,
    config: AgentConfig,
    attachment: TextAttachment,
    new_workspace: bool,
) {
    open_agent_draft(state, workspace_id, config, Some(attachment), new_workspace);
}

fn open_agent_draft(
    state: &mut State,
    workspace_id: &str,
    config: AgentConfig,
    history: Option<TextAttachment>,
    new_workspace: bool,
) {
    let Some(workspace) = state.workspaces.iter().find(|w| w.id == workspace_id) else {
        return;
    };
    let cwd = if config.cwd.trim().is_empty() {
        config
            .project
            .as_ref()
            .map(|project| &project.checkout)
            .filter(|path| !path.trim().is_empty())
            .unwrap_or(&workspace.path)
            .clone()
    } else {
        config.cwd
    };
    let source_is_git = config.project.as_ref().map(|project| project.is_git);
    // A fork of an agent without a project gets a directory of its own.
    let no_project = config.project.is_none()
        && workspace.project_id.is_empty()
        && workspace.project_root_path.is_empty()
        && crate::sidebar_actions::supports_no_project(state);
    let cwd = if new_workspace && no_project {
        String::new()
    } else {
        cwd
    };
    let form = new_workspace.then(|| {
        if no_project {
            return NewWorkspaceForm {
                project: ForkProject {
                    id: String::new(),
                    name: String::new(),
                    checkout: String::new(),
                    is_git: false,
                    branch: None,
                },
                isolation: WorkspaceIsolation::Directory,
                worktree: WorktreeChoices::default(),
                metadata: EntityMetadata::new(),
            };
        }
        let mut project = config.project.unwrap_or_else(|| ForkProject {
            id: workspace.project_id.clone(),
            name: workspace.project_name.clone(),
            checkout: workspace.path.clone(),
            is_git: workspace.supports_worktrees(),
            branch: workspace.branch.clone(),
        });
        if project.checkout.trim().is_empty() {
            project.checkout.clone_from(&cwd);
        }
        NewWorkspaceForm {
            project,
            isolation: WorkspaceIsolation::Directory,
            worktree: WorktreeChoices::default(),
            metadata: EntityMetadata::new(),
        }
    });
    let model = config.model.or(config.runtime_model);
    let draft = DraftConfig {
        model: model.clone(),
        mode_id: config.mode_id,
        thinking_option_id: config
            .thinking_option_id
            .or(config.runtime_thinking_option_id),
        controls_provider: Some(config.provider.clone()),
        controls: config.toggles,
        controls_loaded: Some(model),
        options: config
            .options
            .iter()
            .filter_map(|(key, value)| value.as_bool().map(|v| (key.clone(), v)))
            .collect(),
        fork: Some(Box::new(ForkSetup {
            from_agent: true,
            source_is_git,
            provider: config.provider,
            cwd,
            options: config.options,
            new_workspace: form,
            history,
        })),
        ..DraftConfig::default()
    };
    open_seeded_draft(state, workspace_id, draft);
}

/// The sidebar's + buttons and ⌘N use the same form without a source conversation.
/// The selected workspace holds its tab. Without one the form stands alone, under an empty id.
pub(crate) fn open_workspace_form(state: &mut State, project: crate::sidebar_model::ProjectInfo) {
    let workspace_id = state
        .selected_workspace()
        .map(|ws| ws.id.clone())
        .unwrap_or_default();
    let is_git = !project.non_git && project_is_git(state, &project.id);
    let draft = DraftConfig {
        fork: Some(Box::new(ForkSetup {
            from_agent: false,
            source_is_git: None,
            provider: PROVIDER_CLAUDE.to_owned(),
            cwd: project.root_path.clone(),
            options: ProviderOptions::new(),
            history: None,
            new_workspace: Some(NewWorkspaceForm {
                project: ForkProject {
                    id: project.id,
                    name: project.name,
                    checkout: project.root_path,
                    is_git,
                    branch: None,
                },
                isolation: WorkspaceIsolation::Directory,
                worktree: WorktreeChoices::default(),
                metadata: EntityMetadata::new(),
            }),
        })),
        ..DraftConfig::default()
    };
    open_seeded_draft(state, &workspace_id, draft);
}

/// Empty projects have no checkout descriptor yet, only the project's own kind.
fn project_is_git(state: &State, id: &str) -> bool {
    state
        .workspaces
        .iter()
        .find(|ws| crate::sidebar_model::project_key(ws) == id)
        .map_or_else(
            || !state.projects.iter().any(|p| p.id == id && p.non_git),
            |ws| ws.supports_worktrees(),
        )
}

fn open_seeded_draft(state: &mut State, workspace_id: &str, draft: DraftConfig) {
    state.page = crate::state::Page::Workspace;
    state.row_menu = None;
    if workspace_id.is_empty() {
        state.leave_workspace();
    } else {
        crate::state::select_workspace(state, workspace_id);
    }
    crate::state::open_draft_tab(state, Some(draft));
}

pub(crate) fn choose_workspace_isolation(
    state: &mut State,
    key: &ComposerDraftKey,
    isolation: WorkspaceIsolation,
) {
    if !state.compose.creating.contains_key(key)
        && let Some(form) = state
            .compose
            .drafts
            .get_mut(key)
            .and_then(|draft| draft.fork.as_mut()?.new_workspace.as_mut())
        && form.project.is_git
    {
        form.isolation = isolation;
        if isolation == WorkspaceIsolation::Directory && form.worktree.pull_request.is_some() {
            form.worktree.selected_ref = None;
            form.worktree.checkout = false;
            clear_workspace_pr(state, key);
        }
        state.compose.branches.entry(key.clone()).or_default();
        request_default_base(state, key);
    }
}

fn request_default_base(state: &mut State, key: &ComposerDraftKey) {
    let Some(setup) = state.compose.drafts.get(key).and_then(|d| d.fork.as_ref()) else {
        return;
    };
    let Some(form) = &setup.new_workspace else {
        return;
    };
    if !state.live_mode || setup.from_agent || form.isolation != WorkspaceIsolation::Worktree {
        return;
    }
    let reply = BranchReply::default();
    state
        .compose
        .branches
        .entry(key.clone())
        .or_default()
        .default_pending = Some(reply.clone());
    send_branch_query(
        state,
        BranchQuery::DefaultBase {
            cwd: form.project.checkout.clone(),
            reply,
        },
    );
}

/// An empty `id` chooses no project.
pub(crate) fn choose_project(state: &mut State, key: &ComposerDraftKey, id: &str) {
    let none = crate::sidebar_actions::no_project();
    let project = if id.is_empty() {
        Some(&none)
    } else {
        state.projects.iter().find(|p| p.id == id)
    };
    let Some(project) = project else {
        return;
    };
    let is_git = !project.non_git && project_is_git(state, id);
    let Some(setup) = state
        .compose
        .drafts
        .get_mut(key)
        .and_then(|d| d.fork.as_mut())
    else {
        return;
    };
    let Some(form) = setup.new_workspace.as_mut() else {
        return;
    };
    let chosen = if id.is_empty() {
        form.has_no_project()
    } else {
        form.project.id == id
    };
    if chosen || state.compose.creating.contains_key(key) {
        return;
    }
    setup.cwd.clone_from(&project.root_path);
    form.project = ForkProject {
        id: project.id.clone(),
        name: project.name.clone(),
        checkout: project.root_path.clone(),
        branch: None,
        is_git,
    };
    if !is_git {
        form.isolation = WorkspaceIsolation::Directory;
    }
    form.worktree = WorktreeChoices::default();
    form.metadata.clear();
    clear_workspace_pr(state, key);
    state
        .compose
        .branches
        .insert(key.clone(), BranchInputs::default());
    request_default_base(state, key);
}

pub(crate) fn workspace_form_mut<'a>(
    state: &'a mut State,
    key: &ComposerDraftKey,
) -> Option<&'a mut NewWorkspaceForm> {
    state
        .compose
        .drafts
        .get_mut(key)?
        .fork
        .as_mut()?
        .new_workspace
        .as_mut()
}

pub(crate) fn clear_workspace_pr(state: &mut State, key: &ComposerDraftKey) {
    if let Some(form) = workspace_form_mut(state, key) {
        form.worktree.pull_request = None;
    }
    if let Some(id) = state
        .compose
        .branches
        .get_mut(key)
        .and_then(|inputs| inputs.pr_attachment.take())
        && let Some(list) = state.compose.attachments.get_mut(key)
    {
        list.retain(|attachment| attachment.id != id);
    }
}

pub(crate) fn choose_workspace_pr(
    state: &mut State,
    key: &ComposerDraftKey,
    item: paseo_protocol::ForgeSearchItem,
    checkout: bool,
) {
    clear_workspace_pr(state, key);
    let Some(form) = workspace_form_mut(state, key) else {
        return;
    };
    form.worktree.selected_ref = item.head_ref_name.as_value().cloned();
    form.worktree.pull_request = Some((item.number, item.project_path.clone()));
    form.worktree.checkout = checkout;
    attach_forge(state, key, item);
    state
        .compose
        .branches
        .entry(key.clone())
        .or_default()
        .pr_attachment = state.compose.attachments[key].last().map(|a| a.id);
}

pub(crate) fn query_branches(state: &mut State, key: &ComposerDraftKey, validate: bool) {
    let Some(form) = state
        .compose
        .drafts
        .get_mut(key)
        .and_then(|d| d.fork.as_mut()?.new_workspace.as_mut())
    else {
        return;
    };
    let cwd = state
        .projects
        .iter()
        .find(|p| p.id == form.project.id)
        .map_or_else(|| form.project.checkout.clone(), |p| p.root_path.clone());
    let inputs = state.compose.branches.entry(key.clone()).or_default();
    let request = if validate {
        let name = inputs.name.text.trim().to_owned();
        form.worktree.branch_name.clone_from(&name);
        inputs.validation = Default::default();
        inputs.validation_pending = false;
        if name.is_empty() {
            return;
        }
        if let Err(error) = paseo_core::workspace_provisioning::validate_branch_slug(&name) {
            let _ = inputs.validation.set(Err(error));
            return;
        }
        if name.ends_with('/') || name.contains("//") {
            let _ = inputs
                .validation
                .set(Err(tr(state.settings.lang(), "無効なブランチ名").into()));
            return;
        }
        inputs.validation_pending = true;
        BranchQuery::Validate {
            cwd,
            name,
            reply: inputs.validation.clone(),
        }
    } else if inputs.pr_tab {
        inputs.prs = Default::default();
        inputs.pr_pending = true;
        BranchQuery::PullRequests {
            cwd,
            query: inputs.search.text.trim().to_owned(),
            reply: inputs.prs.clone(),
        }
    } else {
        inputs.prs = Default::default();
        inputs.pr_pending = false;
        inputs.suggestions = Default::default();
        inputs.suggestions_pending = true;
        BranchQuery::Suggestions {
            cwd,
            query: inputs.search.text.clone(),
            reply: inputs.suggestions.clone(),
        }
    };
    send_branch_query(state, request);
}

fn send_branch_query(state: &State, request: BranchQuery) {
    if !state
        .bridge_commands
        .as_ref()
        .is_some_and(|tx| tx.send(BridgeCommand::Branch(request.clone())).is_ok())
    {
        request.reject(tr(state.settings.lang(), "ホストが接続されていません"));
    }
}

pub(crate) fn remove_chat_history(state: &mut State, key: &ComposerDraftKey) {
    if !state.compose.creating.contains_key(key)
        && let Some(fork) = state
            .compose
            .drafts
            .get_mut(key)
            .and_then(|draft| draft.fork.as_mut())
    {
        fork.history = None;
    }
}

/// Optimistic values of control changes the daemon has not answered yet, each with its
/// request's sequence number.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigOverlay {
    pub model: Option<(u64, Option<String>)>,
    pub thinking: Option<(u64, Option<String>)>,
    pub mode: Option<(u64, String)>,
    pub toggles: BTreeMap<String, (u64, bool)>,
    /// The bundles behind some of the values above.
    applied: Vec<(u64, Box<AgentConfigApply>)>,
    metadata: Vec<(u64, EntityMetadata)>,
}

impl ConfigOverlay {
    fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.thinking.is_none()
            && self.mode.is_none()
            && self.toggles.is_empty()
            && self.applied.is_empty()
            && self.metadata.is_empty()
    }

    fn record(&mut self, seq: u64, change: &ConfigChange) {
        match change {
            ConfigChange::Model(model) => self.model = Some((seq, model.clone())),
            ConfigChange::Thinking(thinking) => self.thinking = Some((seq, thinking.clone())),
            ConfigChange::Mode(mode) => self.mode = Some((seq, mode.clone())),
            ConfigChange::Toggle { key, value } => {
                self.toggles.insert(key.clone(), (seq, *value));
            }
            ConfigChange::Apply(config) => {
                for change in single_changes(config) {
                    self.record(seq, &change);
                }
                self.applied.push((seq, config.clone()));
            }
            ConfigChange::Metadata(patch) => self.metadata.push((seq, patch.clone())),
        }
    }

    /// Removes the change `seq`, returning it.
    fn take(&mut self, seq: u64) -> Option<ConfigChange> {
        if let Some(index) = self.applied.iter().position(|(at, _)| *at == seq) {
            let (_, config) = self.applied.remove(index);
            self.model.take_if(|(at, _)| *at == seq);
            self.thinking.take_if(|(at, _)| *at == seq);
            self.mode.take_if(|(at, _)| *at == seq);
            self.toggles.retain(|_, (at, _)| *at != seq);
            return Some(ConfigChange::Apply(config));
        }
        if let Some(index) = self.metadata.iter().position(|(at, _)| *at == seq) {
            return Some(ConfigChange::Metadata(self.metadata.remove(index).1));
        }
        if self.model.as_ref().is_some_and(|(at, _)| *at == seq) {
            return self
                .model
                .take()
                .map(|(_, model)| ConfigChange::Model(model));
        }
        if self.thinking.as_ref().is_some_and(|(at, _)| *at == seq) {
            return self
                .thinking
                .take()
                .map(|(_, thinking)| ConfigChange::Thinking(thinking));
        }
        if self.mode.as_ref().is_some_and(|(at, _)| *at == seq) {
            return self.mode.take().map(|(_, mode)| ConfigChange::Mode(mode));
        }
        let key = self
            .toggles
            .iter()
            .find(|(_, (at, _))| *at == seq)
            .map(|(key, _)| key.clone())?;
        self.toggles
            .remove(&key)
            .map(|(_, value)| ConfigChange::Toggle { key, value })
    }
}

/// The settings of a bundle the controls can show, one by one.
fn single_changes(config: &AgentConfigApply) -> Vec<ConfigChange> {
    let mut changes = Vec::new();
    if !config.model_id.is_missing() {
        changes.push(ConfigChange::Model(config.model_id.clone().into_option()));
    }
    if !config.thinking_option_id.is_missing() {
        let thinking = config.thinking_option_id.clone().into_option();
        changes.push(ConfigChange::Thinking(thinking));
    }
    if let Some(mode) = &config.mode_id {
        changes.push(ConfigChange::Mode(mode.clone()));
    }
    for (key, value) in config.options.iter().flatten() {
        if let Some(value) = value.as_bool() {
            let key = key.clone();
            changes.push(ConfigChange::Toggle { key, value });
        }
    }
    changes
}

/// A thumbnail's pixels, with the decode handle that fills them.
pub(crate) struct Thumbnail {
    image: Option<Image>,
    failure_reported: bool,
    /// The thumbnail was filled from a failed fetch's fallback, whose decode may still be
    /// running: a later successful read replaces it.
    fallback: bool,
    /// When the thumbnail failed, so retries wait out [`FAILED_THUMBNAIL_RETRY`].
    failed_at: Option<Instant>,
    pub(crate) pixels: Pixels,
}

/// Pixel updates repaint directly, but a failed decode needs a new element tree.
pub(crate) fn poll_thumbnail_errors(store: &mut ComposerStore) -> bool {
    let mut changed = false;
    for tile in store
        .thumbnails
        .values_mut()
        .chain(store.message_thumbnails.values_mut())
    {
        if !tile.failure_reported && tile.failed() {
            tile.failure_reported = true;
            tile.failed_at.get_or_insert_with(Instant::now);
            changed = true;
        }
    }
    changed
}

impl Thumbnail {
    pub(crate) fn failed(&self) -> bool {
        self.image
            .as_ref()
            .is_some_and(|image| image.error().is_some() || image.is_not_found())
    }

    /// Whether the image finished decoding successfully. Measured in one observation: reading
    /// `failed()` and `is_ready()` separately lets a decode fail between them, which Rune still
    /// counts as ready, hiding a finished failure from a fallback that should be replaced (#550).
    fn decoded_ok(&self) -> bool {
        self.image
            .as_ref()
            .is_some_and(|image| image.size().is_some())
    }

    /// Whether a successful read should replace this thumbnail: it already failed, or it is a
    /// fallback whose decode has not finished successfully (and may still fail).
    fn replaceable_by_read(&self) -> bool {
        self.failed() || (self.fallback && !self.decoded_ok())
    }

    /// Whether a failed thumbnail has waited long enough to be requested again. A failure whose
    /// time has not been recorded yet (a corrupt decode before `poll_thumbnail_errors` sees it)
    /// waits for that timestamp rather than being requested again at once (#551).
    fn retry_due(&self, now: Instant) -> bool {
        self.failed()
            && self
                .failed_at
                .is_some_and(|at| now.saturating_duration_since(at) >= FAILED_THUMBNAIL_RETRY)
    }
}

/// Whether the message thumbnail for `key` should be requested: missing, or failed long enough
/// ago that a retry is due.
fn message_thumbnail_needs_fetch(
    thumbnails: &HashMap<MessageImageKey, Thumbnail>,
    key: &MessageImageKey,
    now: Instant,
) -> bool {
    match thumbnails.get(key) {
        None => true,
        Some(thumbnail) => thumbnail.retry_due(now),
    }
}

/// A sent message's text and attachments: shown as a user row at the end of its agent's
/// timeline until the daemon records the message there (upstream `submission.begin`), and kept
/// until the daemon accepts it so a failed send can put them back (upstream
/// `submitAgentInput`). Its attachments' thumbnails stay in [`ComposerStore::thumbnails`].
struct PendingSend {
    key: ComposerDraftKey,
    agent_id: String,
    dispatch: SendDispatch,
    /// The message id it was sent under, which the daemon's `user_message` row carries.
    sent_id: String,
    text: String,
    attachments: Vec<ComposerAttachment>,
    switch: Option<Box<QueuedProviderSwitch>>,
    /// A refused retry needs a fresh id so a remembered refusal cannot repeat forever.
    reused_id: bool,
    /// A queue request stays recoverable until admission, but has no optimistic timeline row.
    queued: bool,
    queue_subscription_interrupted: bool,
    /// The daemon accepted it: only its pending row is left, until the timeline shows it.
    accepted: bool,
}

/// Keep the submitted text untouched for retries and draft restoration.
pub(crate) fn prompt_display<'a>(
    text: &str,
    attachments: &'a [ComposerAttachment],
) -> (String, &'a [ComposerAttachment]) {
    if text.is_empty()
        && attachments.iter().all(|a| match &a.kind {
            AttachmentKind::File { .. } => true,
            AttachmentKind::Restored { value, .. } => {
                matches!(
                    value.as_ref(),
                    AgentAttachment::UploadedFile { role: None, .. }
                )
            }
            AttachmentKind::Image(_) | AttachmentKind::WorkspaceFile { .. } => false,
        })
    {
        let names = attachments
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>();
        return (names.join(", "), &[]);
    }
    (text.to_owned(), attachments)
}

/// A sent message shown at the end of its agent's timeline until the daemon records it.
pub(crate) struct PendingRow<'a> {
    /// The message id it was sent under.
    pub id: &'a str,
    pub text: &'a str,
    pub attachments: &'a [ComposerAttachment],
}

/// What a failed send or creation last put back into a composer: another one put back while
/// the composer still holds exactly this joins it instead of being dropped.
struct Restored {
    text: String,
    attachment_ids: Vec<u64>,
}

/// How sent content went back into its composer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PutBack {
    /// Into an empty composer.
    Alone,
    /// After content an earlier failed send put back, which the user has not changed since.
    Joined,
    /// Not at all: the user has written or attached something there since.
    Dropped,
}

/// A failed send put back into its composer: sent again unchanged, it reuses its message id.
struct Resend {
    text: String,
    attachment_ids: Vec<u64>,
    switch: Option<Box<QueuedProviderSwitch>>,
    message_id: String,
}

/// A fresh client message id, as upstream's app gives every message it sends
/// (`generateMessageId`): the daemon records the prompt in the agent's timeline under it, and a
/// resend with the same id is answered from the daemon's receipt instead of sent twice.
pub(crate) fn client_message_id() -> String {
    format!("msg_{}", paseo_client::new_request_id())
}

/// When (poll seconds) to ask again for something that failed, backing off from one second to
/// every 30 seconds.
#[derive(Default)]
struct Retry {
    at: Option<f64>,
    attempts: u32,
}

impl Retry {
    /// Whether the retry is due at `seconds`; schedules it (and a wake-up) first.
    fn due(&mut self, seconds: f64, tx: &mut Tx) -> bool {
        let Some(due) = self.at else {
            let delay = f64::from(1_u32 << self.attempts.min(5)).min(30.0);
            self.at = Some(seconds + delay);
            tx.wake_after(std::time::Duration::from_secs_f64(delay));
            return false;
        };
        if seconds < due {
            tx.wake_after(std::time::Duration::from_secs_f64(due - seconds));
            return false;
        }
        self.at = None;
        self.attempts = self.attempts.saturating_add(1);
        true
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

type FilePicker = Arc<dyn Fn(bool) -> Option<Vec<PathBuf>> + Send + Sync>;

/// Files the native picker returned for one composer.
struct PickedFiles {
    key: ComposerDraftKey,
    images_only: bool,
    paths: Vec<PathBuf>,
}

/// A draft's agent creation that was sent and not yet answered. Its prompt and attachments
/// left the composer when it was sent (upstream's draft tab clears on submit) and go back
/// should it fail.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Creation {
    /// The prompt it was sent with, shown as the draft's pending message and tab title.
    pub prompt: String,
    /// The draft's tab was closed meanwhile: a created agent is not selected, and a failed
    /// creation reopens the tab so its prompt is not lost.
    pub tab_closed: bool,
    /// The attachments it was sent with, shown in the pending message; their thumbnails stay
    /// in [`ComposerStore::thumbnails`].
    pub attachments: Vec<ComposerAttachment>,
}

/// Walk the selected agent's sent prompts. Optimistic sends are separate from
/// the timeline and only become recallable once the daemon echoes them.
pub(crate) fn recall_prompt(state: &mut State, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    use rune::Key;
    let edit = &state.composer;
    if !matches!(event.key, Key::Up | Key::Down)
        || event.mods != rune::Mods::default()
        || edit.anchor != edit.focus
        || edit.preedit().is_some()
        || state
            .selected_composer_key()
            .is_none_or(|key| key.is_draft())
    {
        return false;
    }
    let next = match (&event.key, state.recalled_prompt) {
        (Key::Up, None) if edit.text.is_empty() => Some(0),
        (Key::Up, Some(i)) if !edit.text[..edit.focus].contains('\n') => Some(i + 1),
        (Key::Down, Some(i)) if !edit.text[edit.focus..].contains('\n') => i.checked_sub(1),
        _ => return false,
    };
    let text = if let Some(index) = next {
        let Some(key) = state.selected_composer_key() else {
            return false;
        };
        let timeline = if key.is_remote() {
            let Some(view) = state.remote_agent.as_ref().filter(|view| {
                key.server_id.as_deref() == Some(view.server_id.as_str())
                    && view.agent_id == key.agent_id
            }) else {
                return false;
            };
            &view.session.timeline
        } else {
            let Some(agent) = state.composer_agent() else {
                return false;
            };
            &agent.timeline
        };
        let mut previous = None;
        let Some(prompt) = timeline
            .iter()
            .rev()
            .filter(|row| row.kind == TimelineKind::User && !row.body.trim().is_empty())
            .map(|row| row.body.as_str())
            .filter(|&text| previous.replace(text) != Some(text))
            .nth(index)
        else {
            return false;
        };
        prompt.to_owned()
    } else {
        String::new()
    };
    state.composer.replace_text(text);
    state.composer_text_changed(next, tx);
    true
}

/// Transient selection and search shared by the mutually exclusive control pickers.
#[derive(Default)]
pub(crate) struct Picker {
    pub resources: Option<search::Resources>,
    pub query: rune::TextEdit,
    /// The key of the row the user moved to; `None` falls back to the selection or the first row.
    pub active: Option<String>,
    pub folds: BTreeMap<String, bool>,
    /// The model picker's open rail entry; `None` follows the current provider.
    pub rail: Option<String>,
    /// Whether arrow keys move through the model picker's rail instead of its list.
    pub rail_focus: bool,
}

/// How much of the toolbar shows, widest first (upstream `ComposerControlDensity`): carets
/// and the effort label go first, with the toggles folding into one 機能 menu, then the mode
/// label. The last two steps fold the settings into the model menu, then hide its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Density {
    Full,
    Condensed,
    Tight,
    Compact,
    IconOnly,
}

/// Everything the composer keeps besides its text.
pub struct ComposerStore {
    pub(crate) profiles: Vec<paseo_core::config::AgentProfile>,
    /// Whether the active owner's composer is fullscreen.
    pub(crate) fullscreen: bool,
    /// Inactive owners whose composer was fullscreen when they were switched away from.
    pub(crate) fullscreen_owners: BTreeSet<ComposerDraftKey>,
    /// An accepted interrupt stays pending until the directory reports the agent stopped.
    pub(crate) cancelling: HashSet<String>,
    /// A remote interrupt stays pending until its host answers or reports the agent stopped.
    pub(crate) cancelling_remote: HashSet<(String, String)>,
    pub(crate) toolbar_density: Option<Density>,
    /// The composer whose toolbar opened `open_menu`; `None` means the selected composer.
    pub(crate) menu_owner: Option<ComposerDraftKey>,
    /// The unfocused pane whose toolbar owns the press now starting, so the pane's leaf
    /// observer leaves focusing to the toolbar button's click.
    pub(crate) pane_toolbar_press: Option<u64>,
    pub(crate) picker: Picker,
    pub(crate) completion: crate::completion::Store,
    pub attachments: BTreeMap<ComposerDraftKey, Vec<ComposerAttachment>>,
    /// The choices of new agents, and under an agent's own key those of the provider its next
    /// message moves it to (see [`provider_switch`]).
    pub drafts: BTreeMap<ComposerDraftKey, DraftConfig>,
    /// The provider switches on their way to the host, as their composers held them.
    pub(crate) sent_switches: BTreeMap<ComposerDraftKey, DraftConfig>,
    /// The control changes that carry what was edited during a switch, by their `seq`.
    pub(crate) switch_edits: BTreeMap<u64, SwitchEdits>,
    /// Those the host refused, until they are retried or dismissed.
    pub(crate) failed_edits: BTreeMap<ComposerDraftKey, (SwitchEdits, String)>,
    /// The plugins that wait for the answer to a control change, by its `seq`.
    plugin_changes: BTreeMap<u64, ChangeReply>,
    /// The profiles of every host whose config was read.
    pub(crate) host_profiles: BTreeMap<String, Vec<paseo_core::config::AgentProfile>>,
    pub(crate) branches: BTreeMap<ComposerDraftKey, BranchInputs>,
    /// Optimistic control changes per agent id.
    pub overlays: BTreeMap<String, ConfigOverlay>,
    catalogs: Vec<ProviderCatalog>,
    pub(crate) catalog_key: Option<CatalogKey>,
    catalog_hash: Option<String>,
    // Never reset on disconnect: even a return to the same cwd must reject late replies.
    catalog_generation: u64,
    catalog_disabled: bool,
    catalog_revalidate: bool,
    catalog_pending: Option<u64>,
    /// The last catalogue request failed; it is asked again on a backoff.
    catalog_failed: bool,
    /// When to ask again for a catalogue the daemon was still loading or failed to send.
    catalog_retry: Retry,
    /// A draft's controls request failed; drafts ask again on a backoff.
    draft_controls_failed: bool,
    draft_controls_retry: Retry,
    /// Sent messages the daemon has not accepted yet, by send id.
    pending_sends: BTreeMap<u64, PendingSend>,
    pub(crate) recorded_attachments: BTreeMap<String, Vec<ComposerAttachment>>,
    /// Failed sends put back into their composers, by composer.
    resends: BTreeMap<ComposerDraftKey, Resend>,
    /// What failed sends last put back into each composer.
    restored: BTreeMap<ComposerDraftKey, Restored>,
    /// Drafts whose agent creation was sent and not yet answered.
    pub creating: BTreeMap<ComposerDraftKey, Creation>,
    /// The agent id each draft's last creation asked for, with that request's fingerprint.
    creation_ids: BTreeMap<ComposerDraftKey, (u64, String)>,
    pub toast: Option<Toast>,
    /// Inline queue feedback by agent.
    pub notices: BTreeMap<String, ComposerNotice>,
    /// A created agent to select once the directory lists it.
    pub pending_selection: Option<(String, String)>,
    /// A file drag is over the conversation column (its drop backdrop shows).
    pub drop_hover: bool,
    /// Which pane's drop zone is under the drag: `None` when nothing is, `Some(u64::MAX)` for
    /// an unsplit pane. Its own backdrop is the only one drawn.
    pub(crate) drop_hover_pane: Option<u64>,
    pub(crate) thumbnails: HashMap<u64, Thumbnail>,
    pub(crate) lightbox: Option<Lightbox>,
    /// Thumbnails of the uploaded images timeline prompts list, by their server and path.
    pub(crate) message_thumbnails: HashMap<MessageImageKey, Thumbnail>,
    fetching_images: HashSet<MessageImageKey>,
    retry_images: HashSet<MessageImageKey>,
    pub(crate) image_cache: Rc<ImageCache>,
    pub(crate) markdown_images: crate::timeline_images::Images,
    pub(crate) plugin_media_images: crate::timeline_images::Images,
    /// Remote pictures in plugin panels and the pull request tab, looked up on every frame.
    pub(crate) frame_images: crate::timeline_images::Images,
    pub(crate) picker_override: Option<FilePicker>,
    picked_sender: Sender<PickedFiles>,
    picked: Receiver<PickedFiles>,
    pub(crate) waker: Option<Waker>,
    next_attachment_id: u64,
    next_seq: u64,
    next_send_id: u64,
    next_mock_agent: u32,
}

impl Default for ComposerStore {
    fn default() -> Self {
        let (picked_sender, picked) = std::sync::mpsc::channel();
        Self {
            profiles: Vec::new(),
            sent_switches: BTreeMap::new(),
            switch_edits: BTreeMap::new(),
            failed_edits: BTreeMap::new(),
            plugin_changes: BTreeMap::new(),
            host_profiles: BTreeMap::new(),
            toolbar_density: None,
            menu_owner: None,
            pane_toolbar_press: None,
            picker: Default::default(),
            fullscreen: false,
            fullscreen_owners: BTreeSet::new(),
            completion: Default::default(),
            attachments: BTreeMap::new(),
            drafts: BTreeMap::new(),
            branches: BTreeMap::new(),
            overlays: BTreeMap::new(),
            catalogs: Vec::new(),
            catalog_key: None,
            catalog_hash: None,
            catalog_generation: 0,
            catalog_disabled: false,
            catalog_revalidate: false,
            catalog_pending: None,
            catalog_failed: false,
            catalog_retry: Retry::default(),
            draft_controls_failed: false,
            draft_controls_retry: Retry::default(),
            pending_sends: BTreeMap::new(),
            recorded_attachments: BTreeMap::new(),
            resends: BTreeMap::new(),
            restored: BTreeMap::new(),
            creating: BTreeMap::new(),
            creation_ids: BTreeMap::new(),
            toast: None,
            notices: BTreeMap::new(),
            pending_selection: None,
            drop_hover: false,
            drop_hover_pane: None,
            thumbnails: HashMap::new(),
            lightbox: None,
            message_thumbnails: HashMap::new(),
            cancelling: HashSet::new(),
            cancelling_remote: HashSet::new(),
            fetching_images: HashSet::new(),
            retry_images: HashSet::new(),
            image_cache: Rc::new(ImageCache::new(Arc::new(|| {}))),
            markdown_images: Default::default(),
            plugin_media_images: crate::timeline_images::Images::with_limits(512 * 1024 * 1024, 64),
            frame_images: crate::timeline_images::Images::with_limits(256 * 1024 * 1024, 256),
            picker_override: None,
            picked_sender,
            picked,
            waker: None,
            next_attachment_id: 1,
            next_seq: 1,
            next_send_id: 1,
            next_mock_agent: 1,
        }
    }
}

impl ComposerStore {
    /// Snapshot order is the menu order, including loading and failed providers.
    pub fn provider_catalogues(&self) -> &[ProviderCatalog] {
        &self.catalogs
    }

    pub fn catalogue(&self, provider: &str) -> Option<&ProviderCatalog> {
        self.catalogs
            .iter()
            .find(|entry| entry.provider == provider)
    }

    pub(crate) fn draft_tab(&self, key: &ComposerDraftKey, id: u32) -> WorkspaceTab {
        if self
            .drafts
            .get(key)
            .and_then(|draft| draft.fork.as_ref())
            .is_some_and(|setup| setup.new_workspace.is_some())
        {
            WorkspaceTab::NewWorkspace { id }
        } else {
            WorkspaceTab::NewAgent { id }
        }
    }

    /// The store the headless app and tests start with: the mock Claude catalogue.
    pub(crate) fn mock() -> Self {
        Self {
            catalogs: vec![ProviderCatalog::mock_claude()],
            ..Self::default()
        }
    }

    /// Uses `waker` to redraw when thumbnails decode and the picker returns.
    pub(crate) fn set_waker(&mut self, waker: Waker) {
        self.image_cache = Rc::new(ImageCache::new(waker.clone()));
        self.waker = Some(waker);
    }

    pub(crate) fn waker(&self) -> Option<Waker> {
        self.waker.clone()
    }

    fn next_attachment_id(&mut self) -> u64 {
        let id = self.next_attachment_id;
        self.next_attachment_id += 1;
        id
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    pub(crate) fn next_send_id(&mut self) -> u64 {
        let id = self.next_send_id;
        self.next_send_id += 1;
        id
    }

    #[cfg(test)]
    pub(crate) fn clear_test_catalogs(&mut self) {
        self.catalogs.clear();
    }

    /// Clears what live mode must not inherit from the mock state.
    pub(crate) fn reset_for_live(&mut self) {
        self.fullscreen_owners.clear();
        self.completion = Default::default();
        self.attachments.clear();
        self.drafts.clear();
        self.sent_switches.clear();
        self.switch_edits.clear();
        self.failed_edits.clear();
        for reply in std::mem::take(&mut self.plugin_changes).into_values() {
            reply.complete(Err(HostCallError::new(plugin::NOT_CONNECTED)));
        }
        self.host_profiles.clear();
        self.overlays.clear();
        self.catalog_disabled = false;
        self.catalogs.clear();
        self.catalog_pending = None;
        self.catalog_key = None;
        self.catalog_hash = None;
        self.catalog_revalidate = true;
        self.catalog_failed = false;
        self.catalog_retry.reset();
        self.draft_controls_failed = false;
        self.draft_controls_retry.reset();
        self.pending_sends.clear();
        self.recorded_attachments.clear();
        self.resends.clear();
        self.restored.clear();
        self.creating.clear();
        self.creation_ids.clear();
        self.toast = None;
        self.notices.clear();
        self.pending_selection = None;
        self.drop_hover = false;
        self.drop_hover_pane = None;
        self.thumbnails.clear();
        self.message_thumbnails.clear();
        self.markdown_images = Default::default();
        self.plugin_media_images.clear();
        self.frame_images.clear();
        self.lightbox = None;
        self.fetching_images.clear();
        self.retry_images.clear();
    }

    /// Forgets everything a closed draft kept besides its text: its attachments, choices and
    /// the agent id its creation asked for.
    pub(crate) fn forget_draft(&mut self, key: &ComposerDraftKey) {
        self.drop_attachments(key);
        self.drafts.remove(key);
        self.branches.remove(key);
        self.creation_ids.remove(key);
        self.resends.remove(key);
        self.restored.remove(key);
    }

    /// Drops the thumbnails of attachments nothing shows any more.
    fn drop_thumbnails(&mut self, attachments: &[ComposerAttachment]) {
        for attachment in attachments {
            self.thumbnails.remove(&attachment.id);
        }
    }

    fn record_attachments(&mut self, message_id: String, mut attachments: Vec<ComposerAttachment>) {
        self.drop_thumbnails(&attachments);
        // Timeline images have their own thumbnails. Keep local chip metadata,
        // including the plugin source id that never went over the wire.
        attachments.retain(|attachment| {
            !matches!(attachment.kind, AttachmentKind::Image(_))
                && attachment.restored_image_path().is_none()
        });
        if !attachments.is_empty() {
            self.recorded_attachments.insert(message_id, attachments);
        }
    }

    pub(crate) fn drop_attachments(&mut self, key: &ComposerDraftKey) {
        if let Some(removed) = self.attachments.remove(key) {
            for attachment in removed {
                self.thumbnails.remove(&attachment.id);
            }
        }
    }
}

impl ProviderCatalog {
    fn into_catalogs(mut self) -> Vec<Self> {
        let rest = std::mem::take(&mut self.additional_providers);
        std::iter::once(self).chain(rest).collect()
    }

    fn needs_retry(&self) -> bool {
        self.loading || self.error.is_some() || self.mode_error.is_some()
    }

    /// Upstream's Claude catalogue (`model-manifest.ts`) for mock mode and the scenes.
    pub fn mock_claude() -> Self {
        let levels = |off: bool| {
            let mut levels = Vec::new();
            if off {
                levels.push(("off", "Off"));
            }
            levels.extend([
                ("low", "Low"),
                ("medium", "Medium"),
                ("high", "High"),
                ("xhigh", "Extra High"),
                ("max", "Max"),
            ]);
            levels
                .into_iter()
                .map(|(id, label)| ThinkingChoice {
                    id: id.to_owned(),
                    label: label.to_owned(),
                })
                .collect::<Vec<_>>()
        };
        let model =
            |id: &str, label: &str, is_default: bool, legacy: bool, off: bool| ModelChoice {
                id: id.to_owned(),
                label: label.to_owned(),
                description: None,
                aliases: Vec::new(),
                is_default,
                legacy,
                thinking: levels(off),
                default_thinking: Some("medium".to_owned()),
            };
        Self {
            provider: PROVIDER_CLAUDE.to_owned(),
            label: Some("Claude".to_owned()),
            models: vec![
                model("claude-opus-5-5", "Opus 5.5", true, false, false),
                model("claude-fable-5-2", "Fable 5.2", false, false, false),
                model("claude-sonnet-5-5", "Sonnet 5.5", false, false, false),
                model("claude-haiku-5-5", "Haiku 5.5", false, false, true),
                model("claude-opus-5", "Opus 5", false, true, false),
                model("claude-sonnet-5", "Sonnet 5", false, true, false),
            ],
            modes: mock_modes(),
            default_mode: Some("auto".to_owned()),
            loading: false,
            error: None,
            mode_error: None,
            shown_models: Vec::new(),
            additional_providers: Vec::new(),
        }
    }

    pub(crate) fn model(&self, id: &str) -> Option<&ModelChoice> {
        self.models
            .iter()
            .find(|model| model.id == id || model.aliases.iter().any(|alias| alias == id))
    }

    pub(crate) fn default_model(&self) -> Option<&ModelChoice> {
        self.models
            .iter()
            .find(|model| model.is_default)
            .or_else(|| self.models.iter().find(|model| !model.legacy))
            .or_else(|| self.models.first())
    }
}

/// Claude's permission modes from `provider-manifest.ts`.
pub(crate) fn mock_modes() -> Vec<ModeChoice> {
    [
        (
            "plan",
            "Plan Mode",
            "Analyze the codebase without executing tools or edits",
        ),
        (
            "default",
            "Always Ask",
            "Prompts for permission the first time a tool is used",
        ),
        (
            "acceptEdits",
            "Accept File Edits",
            "Automatically approves edit-focused tools without prompting",
        ),
        (
            "auto",
            "Auto mode",
            "Uses a model classifier to review permission prompts automatically",
        ),
        (
            "bypassPermissions",
            "Bypass",
            "Skip all permission prompts (use with caution)",
        ),
    ]
    .into_iter()
    .map(|(id, label, description)| ModeChoice {
        id: id.to_owned(),
        label: label.to_owned(),
        description: Some(description.to_owned()),
        is_unattended: Some(id == "bypassPermissions"),
        color_tier: None,
    })
    .collect()
}

/// The toggle controls Claude offers for `model` in mock mode (`buildClaudeControls`): Fast on
/// the Opus, Fable and Mythos lines, Ultracode on models with the extra-high effort.
pub(crate) fn mock_controls(model: Option<&str>) -> Vec<ToggleControl> {
    let model = model.unwrap_or("claude-opus-5-5");
    let mut controls = Vec::new();
    if ["opus", "fable", "mythos"]
        .iter()
        .any(|family| model.contains(family))
    {
        controls.push(ToggleControl {
            key: "fast_mode".to_owned(),
            label: "Fast".to_owned(),
            tooltip: Some("Toggle fast mode".to_owned()),
            value: false,
        });
    }
    if !model.contains("haiku-4") {
        controls.push(ToggleControl {
            key: "ultracode".to_owned(),
            label: "Ultracode".to_owned(),
            tooltip: None,
            value: false,
        });
    }
    controls
}

/// Upstream `formatThinkingOptionLabel`: extra high reads 非常に高い, the rest are sentence
/// cased.
pub fn thinking_label(id: &str, label: &str) -> String {
    localized_thinking_label(Lang::Ja, id, label)
}

pub(crate) fn localized_thinking_label(lang: Lang, id: &str, label: &str) -> String {
    let raw = if label.trim().is_empty() {
        id.trim()
    } else {
        label.trim()
    };
    let compact: String = raw
        .chars()
        .filter(|character| !character.is_whitespace() && !matches!(character, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect();
    if matches!(compact.as_str(), "xhigh" | "extrahigh") || matches!(id, "xhigh" | "extrahigh") {
        return tr(lang, "非常に高い").to_owned();
    }
    format_control_label(raw, true)
}

/// Upstream `formatAgentModeLabel`: the mode's label sentence cased ("Plan Mode" reads
/// "Plan mode"), hyphens kept unless the mode has no label.
pub fn mode_label(mode: &ModeChoice) -> String {
    if mode.label.trim().is_empty() {
        format_control_label(mode.id.trim(), true)
    } else {
        format_control_label(mode.label.trim(), false)
    }
}

/// Upstream `formatControlLabel`: separators become spaces, camel case splits into words, and
/// the result is sentence cased.
fn format_control_label(raw: &str, split_hyphen: bool) -> String {
    let separated: Vec<char> = raw
        .chars()
        .map(|character| {
            if character == '_' || (split_hyphen && character == '-') {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut words = String::with_capacity(raw.len() + 4);
    for (index, &character) in separated.iter().enumerate() {
        let previous = index.checked_sub(1).map(|previous| separated[previous]);
        let next = separated.get(index + 1).copied();
        // `([a-z])([A-Z])` and `([A-Z]+)([A-Z][a-z])` both start a word here.
        let camel = previous.is_some_and(|previous| previous.is_ascii_lowercase())
            && character.is_ascii_uppercase();
        let acronym_end = previous.is_some_and(|previous| previous.is_ascii_uppercase())
            && character.is_ascii_uppercase()
            && next.is_some_and(|next| next.is_ascii_lowercase());
        if camel || acronym_end {
            words.push(' ');
        }
        words.push(character);
    }
    let collapsed = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// Whose controls the composer shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlTarget {
    Agent {
        agent_id: String,
        provider: String,
    },
    Remote {
        server_id: String,
        agent_id: String,
        provider: String,
    },
    Draft(ComposerDraftKey),
    /// The provider a running agent's next message moves it to.
    Switch(ComposerDraftKey),
}

/// What the composer toolbar shows: the selected values resolved against the catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ControlsView {
    pub lang: Lang,
    pub provider: String,
    pub target: ControlTarget,
    /// The model menu's group header: the provider's label.
    pub provider_label: String,
    pub models: Vec<ModelChoice>,
    pub model_id: Option<String>,
    pub model_label: String,
    pub model_loading: bool,
    pub thinking: Vec<ThinkingChoice>,
    pub thinking_id: Option<String>,
    pub modes: Vec<ModeChoice>,
    pub mode_id: Option<String>,
    pub toggles: Vec<ToggleControl>,
    pub usage: Option<ContextUsage>,
    pub session: Box<SessionReport>,
}

impl ControlsView {
    pub(crate) fn compact_model_label(
        &self,
        available: f32,
        measure: impl Fn(&str) -> f32,
    ) -> String {
        if !self.model_loading
            && let Some(effort) = self.thinking_label()
        {
            let combined = format!("{} {effort}", self.model_label);
            if measure(&combined) < available {
                return combined;
            }
        }
        self.model_label.clone()
    }

    pub(crate) fn thinking_label(&self) -> Option<String> {
        if self.model_loading {
            return Some(tr(self.lang, "読み込み中").to_owned());
        }
        let id = self.thinking_id.as_deref()?;
        let label = self
            .thinking
            .iter()
            .find(|choice| choice.id == id)
            .map_or("", |choice| choice.label.as_str());
        Some(localized_thinking_label(self.lang, id, label))
    }

    pub(crate) fn mode_label(&self) -> Option<String> {
        let id = self.mode_id.as_deref()?;
        Some(
            self.modes
                .iter()
                .find(|mode| mode.id == id)
                .map_or_else(|| format_control_label(id, true), mode_label),
        )
    }
}

/// Upstream `resolveAgentModelSelection`: the first candidate the catalogue knows, else the
/// default model; a candidate the catalogue lacks still names itself.
fn resolve_model<'a>(
    catalog: Option<&'a ProviderCatalog>,
    candidates: &[Option<&str>],
) -> (Option<&'a ModelChoice>, Option<String>) {
    for candidate in candidates.iter().flatten() {
        if let Some(model) = catalog.and_then(|catalog| catalog.model(candidate)) {
            return (Some(model), Some(model.id.clone()));
        }
    }
    if let Some(candidate) = candidates.iter().flatten().next() {
        return (None, Some((*candidate).to_owned()));
    }
    let model = catalog.and_then(ProviderCatalog::default_model);
    (model, model.map(|model| model.id.clone()))
}

/// Upstream's effort resolution: the first candidate the model offers, else the model's default;
/// an id the model does not list is still shown (appended to the choices).
fn resolve_thinking(
    model: Option<&ModelChoice>,
    candidates: &[Option<&str>],
) -> (Vec<ThinkingChoice>, Option<String>) {
    let mut choices = model
        .map(|model| model.thinking.clone())
        .unwrap_or_default();
    let listed = |id: &str| choices.iter().any(|choice| choice.id == id);
    let selected = candidates
        .iter()
        .flatten()
        .copied()
        .filter(|id| *id != "default")
        .find(|id| listed(id))
        .map(ToOwned::to_owned)
        .or_else(|| model.and_then(|model| model.default_thinking.clone()))
        .or_else(|| {
            candidates
                .iter()
                .flatten()
                .copied()
                .find(|id| *id != "default")
                .map(ToOwned::to_owned)
        });
    if let Some(id) = &selected
        && !choices.iter().any(|choice| &choice.id == id)
    {
        choices.push(ThinkingChoice {
            id: id.clone(),
            label: String::new(),
        });
    }
    (choices, selected)
}

/// Upstream's Claude provider label when the catalogue names none.
pub(crate) fn provider_label(catalog: Option<&ProviderCatalog>) -> String {
    catalog
        .map(|catalog| {
            catalog
                .label
                .clone()
                .unwrap_or_else(|| catalog.provider.clone())
        })
        .unwrap_or_else(|| "Claude".to_owned())
}

fn model_label(lang: Lang, model: Option<&ModelChoice>, id: Option<&str>, loading: bool) -> String {
    if loading {
        // Upstream ja modelSelector.loadingShort.
        return id.map_or_else(
            || tr(lang, "読み込み中").to_owned(),
            |id| trf(lang, "{0} · 読み込み中", &[id]),
        );
    }
    match (model, id) {
        (Some(model), _) => model.label.clone(),
        (None, Some(id)) => id.to_owned(),
        (None, None) => tr(lang, "既定のモデル").to_owned(),
    }
}

/// A new workspace searches its source checkout until the new one exists.
pub(crate) fn forge_cwd(state: &State) -> Option<&str> {
    let key = state.selected_composer_key()?;
    // Forge search is not routed to remote hosts yet; never search the local workspace for a
    // remote agent's composer (#581).
    if key.is_remote() {
        return None;
    }
    let workspace = state.selected_workspace();
    let (cwd, is_git) = if key.is_draft() {
        match state
            .compose
            .drafts
            .get(&key)
            .and_then(|d| d.fork.as_deref())
        {
            Some(setup) => match &setup.new_workspace {
                Some(form) if form.has_no_project() => return None,
                Some(form) => (&form.project.checkout, Some(form.project.is_git)),
                None => (&setup.cwd, setup.source_is_git),
            },
            None => (&workspace?.path, None),
        }
    } else {
        let config = &state.composer_agent()?.config;
        (&config.cwd, config.project.as_ref().map(|p| p.is_git))
    };
    let cwd = if cwd.trim().is_empty() {
        &workspace?.path
    } else {
        cwd
    };
    let is_git = is_git.unwrap_or_else(|| {
        state
            .workspaces
            .iter()
            .find(|w| w.path == *cwd)
            .or(workspace)
            .is_some_and(|target| {
                target.kind != crate::state::WorkspaceKind::Directory || target.git.is_some()
            })
    });
    (is_git && !cwd.trim().is_empty()).then_some(cwd)
}

/// The selected composer's controls, or `None` without a composer.
pub(crate) fn controls_view(state: &State) -> Option<ControlsView> {
    let key = state.selected_composer_key()?;
    controls_view_for_owner(state, &key)
}

/// The controls of a specific composer, for the selected composer or an unfocused pane.
pub(crate) fn controls_view_for_owner(
    state: &State,
    key: &ComposerDraftKey,
) -> Option<ControlsView> {
    let key = &key.of_agent();
    if let Some(draft) = provider_switch::staged(state, key) {
        let agent = provider_switch::session(state, key)?;
        // The context window stays the running session's until the agent has moved.
        return Some(ControlsView {
            usage: agent.config.usage,
            session: agent.config.session.clone(),
            ..draft_controls(state, draft, ControlTarget::Switch(key.clone()))
        });
    }
    if let Some(server_id) = key.server_id.as_deref() {
        let remote = state.remote_agent.as_ref()?;
        if remote.server_id != server_id || remote.agent_id != key.agent_id {
            return None;
        }
        return Some(remote_controls(state, remote));
    }
    if key.is_draft() {
        let default = DraftConfig::default();
        let draft = state.compose.drafts.get(key).unwrap_or(&default);
        return Some(draft_controls(
            state,
            draft,
            ControlTarget::Draft(key.clone()),
        ));
    }
    let agent = provider_switch::session(state, key)?;
    Some(agent_controls(state, agent))
}

/// The controls of a new agent's draft, or of the provider an agent is about to move to.
fn draft_controls(state: &State, draft: &DraftConfig, target: ControlTarget) -> ControlsView {
    let lang = state.settings.lang();
    let store = &state.compose;
    let loading = |catalog: Option<&ProviderCatalog>| {
        state.live_mode
            && state.is_connected()
            && !store.catalog_disabled
            && (store.catalogs.is_empty()
                || catalog.is_some_and(|c| c.loading && c.models.is_empty()))
    };
    let provider = draft
        .fork
        .as_ref()
        .map(|f| f.provider.as_str())
        .or(draft.provider.as_deref())
        .or_else(|| {
            draft.defaults["provider"]
                .as_str()
                .filter(|id| store.catalogue(id).is_some_and(|c| c.error.is_none()))
        })
        .unwrap_or(PROVIDER_CLAUDE);
    let catalog = store.catalogue(provider);
    let prefs = &draft.defaults["providerPreferences"][provider];
    let remembered = prefs["model"]
        .as_str()
        .filter(|id| catalog.is_some_and(|c| c.model(id).is_some()));
    let (model, mut model_id) = resolve_model(catalog, &[draft.model.as_deref().or(remembered)]);
    let effort = model.and_then(|m| {
        prefs["thinkingByModel"][&m.id]
            .as_str()
            .filter(|id| m.thinking.iter().any(|choice| choice.id == *id))
    });
    let (mut thinking, mut thinking_id) =
        resolve_thinking(model, &[draft.thinking_option_id.as_deref().or(effort)]);
    // A fork may name an alias or an effort the current catalogue no longer lists.
    // Keep the source choice until the user explicitly changes it.
    if draft.is_fork() {
        if draft.model.is_some() {
            model_id.clone_from(&draft.model);
        }
        if let Some(id) = &draft.thinking_option_id {
            thinking_id = Some(id.clone());
            if !thinking.iter().any(|choice| choice.id == *id) {
                thinking.push(ThinkingChoice {
                    id: id.clone(),
                    label: String::new(),
                });
            }
        }
    }
    let modes = catalog
        .map(|catalog| catalog.modes.clone())
        .unwrap_or_default();
    let mode_id = draft
        .mode_id
        .clone()
        .or_else(|| {
            prefs["mode"]
                .as_str()
                .filter(|id| modes.iter().any(|m| m.id == *id))
                .map(str::to_owned)
        })
        .or_else(|| {
            catalog
                .and_then(|catalog| catalog.default_mode.clone())
                .filter(|id| modes.iter().any(|m| m.id == *id))
        });
    // Until the selected model's controls arrive, the previous model's are neither shown
    // nor sent with the creation.
    let loaded = draft.controls_provider.as_deref() == Some(provider)
        && draft.controls_loaded.as_ref() == Some(&model_id);
    let toggles = draft
        .controls
        .iter()
        .filter(|_| loaded)
        .map(|control| ToggleControl {
            value: draft
                .options
                .get(&control.key)
                .copied()
                .or_else(|| match draft.plugin_options.get(&control.key) {
                    // Taken back, whatever set it: the control was listed without it.
                    Some(value) => value.as_bool(),
                    None => draft
                        .profile_options
                        .get(&control.key)
                        .and_then(serde_json::Value::as_bool)
                        .or_else(|| draft.remembered_option(&control.key)),
                })
                .unwrap_or(control.value),
            ..control.clone()
        })
        .collect();
    let model_loading = loading(catalog);
    ControlsView {
        lang,
        target,
        provider: provider.to_owned(),
        provider_label: catalog.map_or_else(
            || {
                if provider == PROVIDER_CLAUDE {
                    "Claude".into()
                } else {
                    provider.to_owned()
                }
            },
            |c| provider_label(Some(c)),
        ),
        models: catalog
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default(),
        model_label: model_label(lang, model, model_id.as_deref(), model_loading),
        model_loading,
        model_id,
        thinking,
        thinking_id,
        modes,
        mode_id,
        toggles,
        usage: None,
        session: Box::default(),
    }
}

/// The controls of a specific agent, for an unfocused pane's composer.
pub(crate) fn controls_view_for_agent(state: &State, agent_id: &str) -> Option<ControlsView> {
    controls_view_for_owner(state, &provider_switch::agent_key(state, agent_id)?)
}

fn remote_overlay_key(server_id: &str, agent_id: &str) -> String {
    format!("remote:{server_id}:{agent_id}")
}

/// The controls of the remote agent shown in the remote view.
pub(crate) fn controls_view_for_remote(
    state: &State,
    server_id: &str,
    agent_id: &str,
) -> Option<ControlsView> {
    controls_view_for_owner(state, &ComposerDraftKey::remote(server_id, agent_id))
}

fn remote_controls(state: &State, remote: &crate::state::RemoteAgentView) -> ControlsView {
    let lang = state.settings.lang();
    let store = &state.compose;
    let catalog = store.catalogue(&remote.session.config.provider);
    let loading = state.live_mode
        && state.is_connected()
        && !store.catalog_disabled
        && (store.catalogs.is_empty() || catalog.is_some_and(|c| c.loading && c.models.is_empty()));
    let key = remote_overlay_key(&remote.server_id, &remote.agent_id);
    let mut view = agent_controls_view(
        lang,
        &remote.session,
        catalog,
        store.overlays.get(&key),
        loading,
    );
    view.target = ControlTarget::Remote {
        server_id: remote.server_id.clone(),
        agent_id: remote.agent_id.clone(),
        provider: remote.session.config.provider.clone(),
    };
    view
}

fn agent_controls(state: &State, agent: &AgentSession) -> ControlsView {
    let lang = state.settings.lang();
    let store = &state.compose;
    let catalog = store.catalogue(&agent.config.provider);
    let loading = state.live_mode
        && state.is_connected()
        && !store.catalog_disabled
        && (store.catalogs.is_empty() || catalog.is_some_and(|c| c.loading && c.models.is_empty()));
    agent_controls_view(lang, agent, catalog, store.overlays.get(&agent.id), loading)
}

struct LiveSelection<'a> {
    model: Option<&'a ModelChoice>,
    model_id: Option<String>,
    thinking: Vec<ThinkingChoice>,
    thinking_id: Option<String>,
}

/// A running agent's model and effort, resolved against the catalogue of its provider.
fn live_selection<'a>(
    config: &AgentConfig,
    catalog: Option<&'a ProviderCatalog>,
    overlay: Option<&ConfigOverlay>,
) -> LiveSelection<'a> {
    let (model, model_id) = match overlay.and_then(|overlay| overlay.model.as_ref()) {
        Some((_, model)) => resolve_model(catalog, &[model.as_deref()]),
        None => resolve_model(
            catalog,
            &[config.runtime_model.as_deref(), config.model.as_deref()],
        ),
    };
    let (thinking, thinking_id) = match overlay.and_then(|overlay| overlay.thinking.as_ref()) {
        Some((_, thinking)) => resolve_thinking(model, &[thinking.as_deref()]),
        None => resolve_thinking(
            model,
            &[
                config.runtime_thinking_option_id.as_deref(),
                config.thinking_option_id.as_deref(),
            ],
        ),
    };
    LiveSelection {
        model,
        model_id,
        thinking,
        thinking_id,
    }
}

fn agent_controls_view(
    lang: Lang,
    agent: &AgentSession,
    catalog: Option<&ProviderCatalog>,
    overlay: Option<&ConfigOverlay>,
    model_loading: bool,
) -> ControlsView {
    let config = &agent.config;
    let catalog = catalog.filter(|catalog| catalog.provider == config.provider);
    let LiveSelection {
        model,
        model_id,
        thinking,
        thinking_id,
    } = live_selection(config, catalog, overlay);
    let modes = if config.modes.is_empty() {
        catalog
            .map(|catalog| catalog.modes.clone())
            .unwrap_or_default()
    } else {
        let mut modes = config.modes.clone();
        for mode in &mut modes {
            if mode.is_unattended.is_none()
                && let Some(definition) =
                    catalog.and_then(|c| c.modes.iter().find(|m| m.id == mode.id))
            {
                mode.is_unattended = definition.is_unattended;
                if definition.color_tier.is_some() {
                    mode.color_tier.clone_from(&definition.color_tier);
                }
            }
        }
        modes
    };
    let mode_id = overlay
        .and_then(|overlay| overlay.mode.as_ref())
        .map(|(_, mode)| mode.clone())
        .or_else(|| config.mode_id.clone());
    let toggles = config
        .toggles
        .iter()
        .map(|toggle| ToggleControl {
            value: overlay
                .and_then(|overlay| overlay.toggles.get(&toggle.key))
                .map_or(toggle.value, |(_, value)| *value),
            ..toggle.clone()
        })
        .collect();
    ControlsView {
        lang,
        // An agent of a provider without a loaded catalogue (an upstream daemon hosts others
        // than Claude) is labelled by its own provider.
        provider_label: match catalog {
            Some(_) => provider_label(catalog),
            None if config.provider != PROVIDER_CLAUDE && !agent.provider.is_empty() => {
                agent.provider.clone()
            }
            None => provider_label(None),
        },
        provider: config.provider.clone(),
        target: ControlTarget::Agent {
            agent_id: agent.id.clone(),
            provider: config.provider.clone(),
        },
        models: catalog
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default(),
        model_label: model_label(lang, model, model_id.as_deref(), model_loading),
        model_loading,
        model_id,
        thinking,
        thinking_id,
        modes,
        mode_id,
        toggles,
        usage: config.usage,
        session: config.session.clone(),
    }
}

/// Applies a change the daemon accepted to an agent's reported config, until its next update.
fn commit_change(config: &mut AgentConfig, change: &ConfigChange) {
    match change {
        ConfigChange::Model(model) => {
            config.model = model.clone();
            config.runtime_model = model.clone();
        }
        ConfigChange::Thinking(thinking) => {
            config.thinking_option_id = thinking.clone();
            config.runtime_thinking_option_id = thinking.clone();
        }
        ConfigChange::Mode(mode) => config.mode_id = Some(mode.clone()),
        ConfigChange::Toggle { key, value } => {
            config.options.insert(key.clone(), (*value).into());
            if let Some(toggle) = config.toggles.iter_mut().find(|toggle| &toggle.key == key) {
                toggle.value = *value;
            }
        }
        ConfigChange::Apply(bundle) => {
            for change in single_changes(bundle) {
                commit_change(config, &change);
            }
            patch_map(&mut config.options, bundle.options.iter().flatten());
        }
        ConfigChange::Metadata(patch) => patch_map(&mut config.metadata, patch),
    }
}

/// Sets each key of `patch`, or removes it for a `null`.
pub(crate) fn patch_map<'a>(
    map: &mut BTreeMap<String, serde_json::Value>,
    patch: impl IntoIterator<Item = (&'a String, &'a serde_json::Value)>,
) {
    for (key, value) in patch {
        if value.is_null() {
            map.remove(key);
        } else {
            map.insert(key.clone(), value.clone());
        }
    }
}

/// Select a listed model in an ordinary draft. Forks are pinned to their source.
pub fn select_draft_model(state: &mut State, provider: &str, model: &str) {
    let Some(key) = state
        .selected_composer_key()
        .filter(ComposerDraftKey::is_draft)
    else {
        return;
    };
    if state.compose.creating.contains_key(&key)
        || state
            .compose
            .catalogue(provider)
            .filter(|c| c.error.is_none())
            .and_then(|c| c.model(model))
            .is_none()
    {
        return;
    }
    let Some(view) = controls_view(state) else {
        return;
    };
    if view.provider != provider {
        let draft = state.compose.drafts.entry(key).or_default();
        if draft.is_fork() {
            return;
        }
        draft.reset_provider(provider, state.prefs.create_agent_preferences());
    }
    apply_change(state, ConfigChange::Model(Some(model.to_owned())));
}

fn remember_choice(
    state: &mut State,
    provider: &str,
    model: Option<&str>,
    change: &ConfigChange,
    live: bool,
) {
    match change {
        ConfigChange::Model(Some(id)) => {
            state
                .prefs
                .remember_agent_choices(provider, Some(id), None, None)
        }
        ConfigChange::Mode(mode) => {
            state
                .prefs
                .remember_agent_choices(provider, None, Some(mode), None)
        }
        ConfigChange::Thinking(Some(effort)) => {
            if let Some(id) = model {
                state.prefs.remember_agent_choices(
                    provider,
                    live.then_some(id),
                    None,
                    Some((id, effort)),
                );
            }
        }
        ConfigChange::Toggle { key, value } => {
            state.prefs.remember_agent_option(provider, key, *value)
        }
        ConfigChange::Apply(config) => {
            let model = config.model_id.as_value().map(String::as_str).or(model);
            for change in single_changes(config) {
                remember_choice(state, provider, model, &change, live);
            }
        }
        ConfigChange::Model(None) | ConfigChange::Thinking(None) | ConfigChange::Metadata(_) => {}
    }
}

/// Changes one control of the selected composer: the draft's choice, or (optimistically) the
/// agent's config through the daemon.
pub(crate) fn apply_change(state: &mut State, change: ConfigChange) {
    crate::state::set_open_menu(state, None);
    let Some(view) = controls_view(state) else {
        return;
    };
    apply_view_change(state, view, change);
}

/// Applies a control change for `target`'s own composer: the selected one or an unfocused
/// pane's toolbar.
pub(crate) fn apply_change_target(state: &mut State, target: &ControlTarget, change: ConfigChange) {
    match target {
        ControlTarget::Agent { agent_id, .. } => apply_change_for(state, agent_id, change),
        ControlTarget::Remote {
            server_id,
            agent_id,
            provider,
        } => change_remote_agent_config(state, server_id, agent_id, provider, change),
        ControlTarget::Draft(_) => apply_change(state, change),
        ControlTarget::Switch(key) => {
            crate::state::set_open_menu(state, None);
            if let Some(view) = controls_view_for_owner(state, key) {
                apply_view_change(state, view, change);
            }
        }
    }
}

/// Changes one control of a specific agent, for an unfocused pane's toolbar.
pub(crate) fn apply_change_for(state: &mut State, agent_id: &str, change: ConfigChange) {
    crate::state::set_open_menu(state, None);
    let Some(view) = controls_view_for_agent(state, agent_id) else {
        return;
    };
    apply_view_change(state, view, change);
}

fn apply_view_change(state: &mut State, view: ControlsView, change: ConfigChange) {
    match view.target {
        // The choices were already sent with the creation: a change now would show but never
        // apply.
        ref target if provider_switch::locked(state, target) => {}
        ControlTarget::Draft(ref key) | ControlTarget::Switch(ref key) => {
            if key.is_draft() || matches!(change, ConfigChange::Toggle { .. }) {
                remember_choice(
                    state,
                    &view.provider,
                    view.model_id.as_deref(),
                    &change,
                    false,
                );
            }
            let key = key.clone();
            let draft = state.compose.drafts.entry(key).or_default();
            draft.provider = Some(view.provider.clone());
            match change {
                ConfigChange::Model(model) => {
                    if !draft.is_fork() {
                        draft.defaults = state.prefs.create_agent_preferences().clone();
                    }
                    draft.profile_system_prompt = None;
                    draft.profile_options.clear();
                    draft.thinking_option_id = None;
                    draft.model = model;
                }
                ConfigChange::Thinking(thinking) => draft.thinking_option_id = thinking,
                ConfigChange::Mode(mode) => draft.mode_id = Some(mode),
                ConfigChange::Toggle { key, value } => {
                    draft.plugin_options.remove(&key);
                    draft.options.insert(key, value);
                }
                ConfigChange::Metadata(patch) => patch_map(&mut draft.metadata, &patch),
                // Bundles only go to running agents.
                ConfigChange::Apply(_) => {}
            }
            ensure_draft_controls(state);
        }
        ControlTarget::Agent { agent_id, provider } => {
            if !state.live_mode || !matches!(change, ConfigChange::Model(_)) {
                remember_choice(state, &provider, view.model_id.as_deref(), &change, true);
            }
            change_agent_config(state, &agent_id, &provider, change);
        }
        ControlTarget::Remote {
            server_id,
            agent_id,
            provider,
        } => {
            change_remote_agent_config(state, &server_id, &agent_id, &provider, change);
        }
    }
}

fn change_agent_config(state: &mut State, agent_id: &str, provider: &str, change: ConfigChange) {
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::AgentConfigChanged {
                agent_id: agent_id.to_owned(),
                change: change.clone(),
            });
        if let Some(agent) = state.agent_by_id_mut(agent_id) {
            commit_change(&mut agent.config, &change);
            if let ConfigChange::Model(model) = &change {
                let values: BTreeMap<String, bool> = agent
                    .config
                    .toggles
                    .iter()
                    .map(|toggle| (toggle.key.clone(), toggle.value))
                    .collect();
                agent.config.toggles = mock_controls(model.as_deref())
                    .into_iter()
                    .map(|mut toggle| {
                        toggle.value = values.get(&toggle.key).copied().unwrap_or(false);
                        toggle
                    })
                    .collect();
            }
        }
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "設定を変更できませんでした").to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return;
    }
    let seq = state.compose.next_seq();
    let overlay = state
        .compose
        .overlays
        .entry(agent_id.to_owned())
        .or_default();
    overlay.record(seq, &change);
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::SetAgentConfig {
                agent_id: agent_id.to_owned(),
                provider: provider.to_owned(),
                seq,
                change,
            })
            .is_ok()
    });
    if !sent {
        finish_config_change(
            state,
            agent_id,
            seq,
            Some(tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned()),
            None,
        );
    }
}

fn change_remote_agent_config(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    provider: &str,
    change: ConfigChange,
) {
    if !state.live_mode {
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "設定を変更できませんでした").to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return;
    }
    let seq = state.compose.next_seq();
    let key = remote_overlay_key(server_id, agent_id);
    let overlay = state.compose.overlays.entry(key).or_default();
    overlay.record(seq, &change);
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::SetRemoteAgentConfig {
                server_id: server_id.to_owned(),
                agent_id: agent_id.to_owned(),
                provider: provider.to_owned(),
                seq,
                change,
            })
            .is_ok()
    });
    if !sent {
        finish_remote_config_change(
            state,
            server_id,
            agent_id,
            seq,
            Some(tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned()),
            None,
        );
    }
}

/// The remote host answered an interrupt requested from the remote view: release its stop
/// button, showing `result`'s error when the stop failed.
pub(crate) fn finish_remote_interrupt(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    result: Result<(), String>,
) {
    state
        .compose
        .cancelling_remote
        .remove(&(server_id.to_owned(), agent_id.to_owned()));
    if let Err(message) = result {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "中断要求を送信できませんでした").to_owned(),
            message,
        });
    }
}

/// The remote host answered control change `seq`: an accepted change is kept until the next
/// snapshot reports it; a refused one is reverted with a visible error.
pub(crate) fn finish_remote_config_change(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    seq: u64,
    error: Option<String>,
    notice: Option<ProviderNotice>,
) {
    let key = remote_overlay_key(server_id, agent_id);
    let change = state
        .compose
        .overlays
        .get_mut(&key)
        .and_then(|overlay| overlay.take(seq));
    if state
        .compose
        .overlays
        .get(&key)
        .is_some_and(ConfigOverlay::is_empty)
    {
        state.compose.overlays.remove(&key);
    }
    let accepted = error.is_none();
    let kept = provider_switch::edits_answered(state, seq, error.as_deref());
    match error {
        Some(_) if kept => {}
        Some(message) => {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "設定を変更できませんでした").to_owned(),
                message,
            });
        }
        None => {
            if let Some(change) = change
                && let Some(view) = state.remote_agent.as_mut()
                && view.server_id == server_id
                && view.agent_id == agent_id
            {
                commit_change(&mut view.session.config, &change);
            }
        }
    }
    if let Some(notice) = notice.filter(|notice| !notice.message.trim().is_empty()) {
        state.compose.toast = Some(Toast::of_provider(notice));
    }
    if accepted {
        ensure_remote_controls(state);
    }
}

/// The daemon answered control change `seq`: an accepted change is kept until the agent's next
/// update reports it; a refused one is reverted with a visible error.
pub(crate) fn finish_config_change(
    state: &mut State,
    agent_id: &str,
    seq: u64,
    error: Option<String>,
    notice: Option<ProviderNotice>,
) {
    let change = state
        .compose
        .overlays
        .get_mut(agent_id)
        .and_then(|overlay| overlay.take(seq));
    if state
        .compose
        .overlays
        .get(agent_id)
        .is_some_and(ConfigOverlay::is_empty)
    {
        state.compose.overlays.remove(agent_id);
    }
    let kept = provider_switch::edits_answered(state, seq, error.as_deref());
    let plugin = state.compose.plugin_changes.remove(&seq);
    let by_plugin = plugin.is_some();
    if let Some(reply) = plugin {
        reply.complete(
            error
                .clone()
                .map_or(Ok(()), |error| Err(HostCallError::new(error))),
        );
    }
    match error {
        Some(_) if kept || by_plugin => {}
        Some(message) => {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "設定を変更できませんでした").to_owned(),
                message,
            });
        }
        None => {
            if let Some(change) = change
                && let Some(agent) = state.agent_by_id_mut(agent_id)
            {
                commit_change(&mut agent.config, &change);
                if let ConfigChange::Model(Some(id)) = change
                    && !by_plugin
                {
                    let provider = agent.config.provider.clone();
                    state
                        .prefs
                        .remember_agent_choices(&provider, Some(&id), None, None);
                }
            }
        }
    }
    if let Some(notice) = notice.filter(|notice| !notice.message.trim().is_empty()) {
        state.compose.toast = Some(Toast::of_provider(notice));
    }
}

pub(crate) fn show_notice(state: &mut State, agent_id: &str, notice: ProviderNotice) {
    state.compose.notices.insert(
        agent_id.to_owned(),
        ComposerNotice {
            agent_id: agent_id.to_owned(),
            duration: notice.duration(),
            message: notice.message,
            shown_until: None,
        },
    );
}

/// Wakes only trigger a poll. Always consult the current toast's own deadline.
pub(crate) fn expire_notice(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut expired = false;
    let mut next = None;
    if let Some(toast) = &mut state.compose.toast {
        let until = *toast.shown_until.get_or_insert(now + toast.seconds);
        if now >= until {
            state.compose.toast = None;
            expired = true;
        } else {
            next = Some(until);
        }
    }
    let before = state.compose.notices.len();
    state.compose.notices.retain(|_, notice| {
        let until = *notice.shown_until.get_or_insert(now + notice.duration);
        if now >= until {
            return false;
        }
        next = Some(next.map_or(until, |next: f64| next.min(until)));
        true
    });
    if let Some(next) = next {
        tx.wake_at(next);
    }
    expired || state.compose.notices.len() != before
}

/// Queue feedback belongs only to the selected agent.
pub(crate) fn selected_notice(state: &State) -> Option<&str> {
    let key = state.selected_composer_key()?;
    if key.is_draft() {
        return None;
    }
    state
        .compose
        .notices
        .get(&key.queue_key())
        .map(|notice| notice.message.as_str())
}

/// Flips a toggle control of the selected composer.
#[cfg(test)]
pub(crate) fn toggle_option(state: &mut State, key: &str) {
    let Some(view) = controls_view(state) else {
        return;
    };
    let target = view.target.clone();
    toggle_option_target(state, &target, key);
}

/// Flips a toggle control of `target`'s own composer.
pub(crate) fn toggle_option_target(state: &mut State, target: &ControlTarget, key: &str) {
    let view = match target {
        ControlTarget::Agent { agent_id, .. } => controls_view_for_agent(state, agent_id),
        ControlTarget::Remote {
            server_id,
            agent_id,
            ..
        } => controls_view_for_remote(state, server_id, agent_id),
        ControlTarget::Draft(_) => controls_view(state),
        ControlTarget::Switch(key) => controls_view_for_owner(state, key),
    };
    let Some(view) = view else {
        return;
    };
    let Some(value) = view
        .toggles
        .iter()
        .find(|toggle| toggle.key == key)
        .map(|toggle| !toggle.value)
    else {
        return;
    };
    apply_change_target(
        state,
        target,
        ConfigChange::Toggle {
            key: key.to_owned(),
            value,
        },
    );
}

fn selected_catalog(state: &State) -> CatalogKey {
    // A plugin's chat may be with an agent of another workspace.
    let chat = state.chat_composer_key();
    if chat.is_none()
        && let Some(remote) = &state.remote_agent
    {
        return CatalogKey::new(&remote.server_id, Some(remote.session.config.cwd.as_str()));
    }
    let workspace = match chat {
        Some(chat) => state.workspaces.iter().find(|w| w.id == chat.workspace_id),
        None => state.selected_workspace(),
    };
    CatalogKey::new(
        &crate::state::displayed_host_id(state),
        workspace.map(|workspace| workspace.path.as_str()),
    )
}

/// Hydrate synchronously on selection, then revalidate once per connection and cwd.
pub(crate) fn ensure_catalog(state: &mut State) {
    if !state.live_mode {
        return;
    }
    let key = selected_catalog(state);
    if state.compose.catalog_key.as_ref() != Some(&key) {
        state.compose.catalog_disabled = false;
        let cached = key.read(&state.provider_cache);
        state.compose.catalog_hash = cached.as_ref().and_then(|entry| entry.hash.clone());
        state.compose.catalogs = cached
            .map(|entry| entry.catalog.into_catalogs())
            .unwrap_or_default();
        state.compose.catalog_revalidate = true;
        state.compose.catalog_key = Some(key);
        state.compose.catalog_pending = None;
        state.compose.catalog_failed = false;
        state.compose.catalog_retry.reset();
        profiles::show_profiles(state);
    } else if (!state.compose.catalog_revalidate
        && (!state.compose.catalogs.is_empty() || state.compose.catalog_disabled))
        || state.compose.catalog_pending.is_some()
        || state.compose.catalog_failed
    {
        return;
    }
    if state.is_connected() {
        request_catalog(state);
    }
}

pub(crate) fn request_catalog(state: &mut State) {
    let Some(key) = &state.compose.catalog_key else {
        return;
    };
    state.compose.catalog_revalidate = false;
    state.compose.catalog_generation += 1;
    let generation = state.compose.catalog_generation;
    let command = if let Some(remote) = &state.remote_agent {
        BridgeCommand::FetchRemoteProviders {
            server_id: remote.server_id.clone(),
            generation,
            cwd: key.cwd.clone(),
            if_none_match: state.compose.catalog_hash.clone(),
        }
    } else {
        BridgeCommand::FetchProviders {
            generation,
            cwd: key.cwd.clone(),
            if_none_match: state.compose.catalog_hash.clone(),
        }
    };
    let sent = state
        .bridge_commands
        .as_ref()
        .is_some_and(|commands| commands.send(command).is_ok());
    state.compose.catalog_pending = sent.then_some(generation);
    state.compose.catalog_failed = !sent;
    profiles::request_profiles(state);
}

/// Makes sure the selected draft knows the toggle controls of its model (upstream
/// `provider.controls.list.request`).
pub(crate) fn ensure_draft_controls(state: &mut State) {
    ensure_catalog(state);
    let Some(key) = state.selected_composer_key().map(|key| key.of_agent()) else {
        return;
    };
    provider_switch::settle(state, &key);
    let switching = provider_switch::staged(state, &key).is_some();
    if !key.is_draft() && !switching {
        if key.is_remote() {
            ensure_remote_controls(state);
        }
        return;
    }
    state
        .compose
        .drafts
        .entry(key.clone())
        .or_insert_with(|| DraftConfig {
            defaults: state.prefs.create_agent_preferences().clone(),
            ..Default::default()
        });
    let Some(view) = controls_view(state) else {
        return;
    };
    let draft = state.compose.drafts.get(&key);
    let fork = draft.and_then(|draft| draft.fork.as_deref());
    let options = draft
        .map(|draft| draft.draft_creation_options(&view.toggles))
        .unwrap_or_default();
    if state.compose.catalogue(&view.provider).is_none() {
        return;
    }
    let requested = draft.is_some_and(|draft| {
        draft.controls_provider.as_ref() == Some(&view.provider)
            && draft.controls_model.as_ref() == Some(&view.model_id)
            && draft.controls_options.as_ref() == Some(&options)
    });
    if requested {
        return;
    }
    if !state.live_mode {
        let draft = state.compose.drafts.entry(key).or_default();
        draft.controls_provider = Some(view.provider.clone());
        let controls = if view.provider == PROVIDER_CLAUDE {
            mock_controls(view.model_id.as_deref())
        } else {
            Vec::new()
        };
        draft.list_controls(controls.into());
        draft.controls_loaded = Some(view.model_id.clone());
        draft.controls_model = Some(view.model_id);
        draft.controls_options = Some(options);
        return;
    }
    if !state.is_connected() || state.compose.draft_controls_failed {
        return;
    }
    let agent = provider_switch::session(state, &key);
    let Some(cwd) = fork
        .map(|setup| setup.cwd.clone())
        .or_else(|| agent.map(|agent| agent.config.cwd.clone()))
        .or_else(|| {
            state
                .selected_workspace()
                .map(|workspace| workspace.path.clone())
        })
    else {
        return;
    };
    let query = DraftControlsQuery {
        provider: view.provider.clone(),
        workspace_id: key.workspace_id.clone(),
        draft_id: key.agent_id.clone(),
        cwd,
        model: view.model_id.clone(),
        mode_id: view.mode_id.clone(),
        thinking_option_id: view.thinking_id.clone(),
        options: options.clone(),
    };
    let command = match &key.server_id {
        Some(server_id) => BridgeCommand::FetchRemoteAgentControls {
            server_id: server_id.clone(),
            agent_id: key.agent_id.clone(),
            options: options.clone(),
            query,
        },
        None => BridgeCommand::FetchDraftControls(query),
    };
    let sent = state
        .bridge_commands
        .as_ref()
        .is_some_and(|commands| commands.send(command).is_ok());
    if sent {
        let draft = state.compose.drafts.entry(key).or_default();
        if draft.controls_provider.as_ref() != Some(&view.provider) {
            draft.controls_loaded = None;
        }
        draft.controls_provider = Some(view.provider);
        draft.controls_model = Some(view.model_id);
        draft.controls_options = Some(options);
    }
}

/// Makes sure the remote agent knows the toggle controls of its current model through its
/// host's routed connection (upstream `provider.controls.list.request`).
pub(crate) fn ensure_remote_controls(state: &mut State) {
    if !state.live_mode {
        return;
    }
    let Some(view) = controls_view(state) else {
        return;
    };
    let ControlTarget::Remote {
        server_id,
        agent_id,
        provider,
    } = view.target.clone()
    else {
        return;
    };
    if state.compose.catalogue(&provider).is_none() {
        return;
    }
    let Some(remote) = state.remote_agent.as_ref() else {
        return;
    };
    if remote.server_id != server_id || remote.agent_id != agent_id {
        return;
    }
    let requested = if remote.controls_provider.as_deref() == Some(provider.as_str()) {
        remote.controls_model.clone()
    } else {
        None
    };
    if requested.as_ref() == Some(&view.model_id) {
        return;
    }
    if !state.is_connected() {
        return;
    }
    let cwd = remote.session.config.cwd.clone();
    if cwd.trim().is_empty() {
        return;
    }
    // Send the agent's current option values (including pending toggles) so the host lists the
    // controls with those values instead of the provider defaults (#582).
    let mut options = remote.session.config.options.clone();
    if let Some(overlay) = state
        .compose
        .overlays
        .get(&remote_overlay_key(&server_id, &agent_id))
    {
        for (key, (_, value)) in &overlay.toggles {
            options.insert(key.clone(), (*value).into());
        }
    }
    let query = DraftControlsQuery {
        provider: provider.clone(),
        workspace_id: String::new(),
        draft_id: agent_id.clone(),
        cwd,
        model: view.model_id.clone(),
        mode_id: view.mode_id.clone(),
        thinking_option_id: view.thinking_id.clone(),
        options: ProviderOptions::new(),
    };
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::FetchRemoteAgentControls {
                server_id: server_id.clone(),
                agent_id: agent_id.clone(),
                query,
                options,
            })
            .is_ok()
    });
    if sent
        && let Some(remote) = state.remote_agent.as_mut()
        && remote.server_id == server_id
        && remote.agent_id == agent_id
    {
        if remote.controls_provider.as_deref() != Some(provider.as_str()) {
            remote.controls_loaded = None;
        }
        remote.controls_provider = Some(provider);
        remote.controls_model = Some(view.model_id);
    }
}

/// The remote host listed the agent's toggle controls.
pub(crate) fn remote_controls_loaded(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    provider: &str,
    model: Option<String>,
    toggles: Vec<ToggleControl>,
) {
    let key = ComposerDraftKey::remote(server_id, agent_id);
    if let Some(draft) = state.compose.drafts.get_mut(&key)
        && draft.controls_provider.as_deref() == Some(provider)
        && draft.controls_model.as_ref() == Some(&model)
    {
        draft.list_controls(toggles.into());
        draft.controls_loaded = Some(model);
        return;
    }
    let Some(remote) = state.remote_agent.as_mut() else {
        return;
    };
    if remote.server_id != server_id || remote.agent_id != agent_id {
        return;
    }
    if remote.controls_provider.as_deref() != Some(provider)
        || remote.controls_model.as_ref() != Some(&model)
    {
        return;
    }
    // Keep the values the snapshot reports (or the user changed) over the host's response so a
    // provider default never replaces an actual toggle value (#582).
    let values: BTreeMap<String, bool> = remote
        .session
        .config
        .options
        .iter()
        .filter_map(|(key, value)| value.as_bool().map(|value| (key.clone(), value)))
        .collect();
    remote.session.config.toggles = toggles
        .into_iter()
        .map(|mut toggle| {
            if let Some(value) = values.get(&toggle.key) {
                toggle.value = *value;
            }
            toggle
        })
        .collect();
    remote.controls_loaded = Some(model);
}

/// The remote host could not list the agent's toggle controls.
pub(crate) fn remote_controls_failed(
    state: &mut State,
    server_id: &str,
    agent_id: &str,
    provider: &str,
    model: Option<String>,
) {
    let Some(remote) = state.remote_agent.as_mut() else {
        return;
    };
    if remote.server_id != server_id || remote.agent_id != agent_id {
        return;
    }
    if remote.controls_provider.as_deref() == Some(provider)
        && remote.controls_model.as_ref() == Some(&model)
    {
        remote.controls_model = None;
    }
}

/// Whether a draft's controls response answers the query it last asked for.
fn draft_controls_current(
    drafts: &BTreeMap<ComposerDraftKey, DraftConfig>,
    key: &ComposerDraftKey,
    provider: &str,
    model: &Option<String>,
    options: &ProviderOptions,
) -> bool {
    drafts.get(key).is_some_and(|draft| {
        draft.controls_provider.as_deref() == Some(provider)
            && draft.controls_model.as_ref() == Some(model)
            && draft.controls_options.as_ref() == Some(options)
    })
}

/// The controls a host lists for a draft.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListedControls {
    pub toggles: Vec<ToggleControl>,
    /// The keys of the selects.
    pub selects: Vec<String>,
    /// What the agent would be created with, the provider's defaults included.
    pub options: ProviderOptions,
}

impl From<Vec<ToggleControl>> for ListedControls {
    fn from(toggles: Vec<ToggleControl>) -> Self {
        Self {
            toggles,
            ..Self::default()
        }
    }
}

/// The daemon listed a draft's controls.
pub(crate) fn draft_controls_loaded(
    state: &mut State,
    workspace_id: &str,
    draft_id: &str,
    provider: &str,
    model: Option<String>,
    options: ProviderOptions,
    controls: impl Into<ListedControls>,
) {
    let key = ComposerDraftKey::new(workspace_id, draft_id);
    // Only the answer to the current query changes the shared retry state (#665).
    if !draft_controls_current(&state.compose.drafts, &key, provider, &model, &options) {
        return;
    }
    state.compose.draft_controls_retry.reset();
    let mut refetch = false;
    if let Some(draft) = state.compose.drafts.get_mut(&key) {
        let mut controls = controls.into();
        let resolved = std::mem::take(&mut controls.options);
        draft.resolved_options = Some((resolved, options.clone()));
        draft.list_controls(controls);
        draft.controls_loaded = Some(model);
        // Listing the controls can bring previously set options back into the creation
        // options, so the options queried with may no longer be what creation sends. Forget
        // the query key and ask again with the effective options (#664).
        if draft.draft_creation_options(&draft.controls) != options {
            draft.controls_options = None;
            refetch = true;
        }
    }
    if refetch && state.selected_composer_key().as_ref() == Some(&key) {
        ensure_draft_controls(state);
    }
}

/// A draft's controls request failed: the draft forgets it asked, and drafts ask again on a
/// backoff ([`retry_failed_requests`]).
pub(crate) fn draft_controls_failed(
    state: &mut State,
    workspace_id: &str,
    draft_id: &str,
    provider: &str,
    model: Option<String>,
    options: ProviderOptions,
) {
    let key = ComposerDraftKey::new(workspace_id, draft_id);
    // A failure for a superseded query leaves the draft and the shared retry state alone (#665).
    if !draft_controls_current(&state.compose.drafts, &key, provider, &model, &options) {
        return;
    }
    if let Some(draft) = state.compose.drafts.get_mut(&key) {
        draft.controls_model = None;
    }
    state.compose.draft_controls_failed = true;
}

fn current_request(state: &State, generation: u64) -> bool {
    state.compose.catalog_pending == Some(generation)
        && state.compose.catalog_key.as_ref() == Some(&selected_catalog(state))
}

pub(crate) fn catalog_loaded(
    state: &mut State,
    generation: u64,
    hash: Option<String>,
    catalogs: Vec<ProviderCatalog>,
    claude_disabled: bool,
) {
    if current_request(state, generation) {
        install_catalog(
            state,
            selected_catalog(state),
            hash,
            catalogs,
            claude_disabled,
        );
    }
}

/// Share the same cache and retry rules for GET responses and snapshot pushes.
fn install_catalog(
    state: &mut State,
    key: CatalogKey,
    mut hash: Option<String>,
    mut catalogs: Vec<ProviderCatalog>,
    claude_disabled: bool,
) {
    let current =
        state.compose.catalog_key.as_ref() == Some(&key) && key == selected_catalog(state);
    let previous = key
        .read(&state.provider_cache)
        .map(|entry| entry.catalog.into_catalogs())
        .unwrap_or_default();
    let mut retry = catalogs.iter().any(ProviderCatalog::needs_retry);
    for catalog in &mut catalogs {
        if let Some(old) = previous.iter().find(|old| old.provider == catalog.provider) {
            if catalog.loading || catalog.error.is_some() {
                *catalog = old.clone();
            } else if catalog.mode_error.is_some() {
                catalog.modes.clone_from(&old.modes);
                catalog.default_mode.clone_from(&old.default_mode);
            }
        }
    }
    // Only an explicit disable can evict a previously usable Claude catalogue.
    if !claude_disabled
        && !catalogs.iter().any(|c| c.provider == PROVIDER_CLAUDE)
        && let Some(old) = previous.into_iter().find(|c| c.provider == PROVIDER_CLAUDE)
    {
        catalogs.push(old);
        retry = true;
    }
    // A hash validates the entire snapshot. Never accept a 304 for partial choices.
    if retry || catalogs.is_empty() {
        hash = None;
    }
    let mut usable = catalogs.iter().filter(|c| !c.loading && c.error.is_none());
    if let Some(first) = usable.next() {
        let mut cached = first.clone();
        cached.additional_providers = usable.cloned().collect();
        key.write(&mut state.provider_cache, &hash, &cached);
    } else if claude_disabled {
        key.invalidate(&mut state.provider_cache);
    }
    if !current {
        return;
    }
    state.compose.catalog_pending = None;
    state.compose.catalog_revalidate = false;
    state.compose.catalog_disabled = claude_disabled && catalogs.is_empty();
    state.compose.catalog_failed = retry;
    if !retry {
        state.compose.catalog_retry.reset();
    }
    state.compose.catalog_hash = hash;
    state.compose.catalogs = catalogs;
    for draft in state.compose.drafts.values_mut() {
        draft.controls_model = None;
    }
    ensure_draft_controls(state);
}

pub(crate) fn catalog_not_modified(state: &mut State, generation: u64, hash: String) {
    if current_request(state, generation) && state.compose.catalog_hash.as_ref() == Some(&hash) {
        state.compose.catalog_pending = None;
        state.compose.catalog_failed = false;
        state.compose.catalog_retry.reset();
    }
}

pub(crate) fn catalog_failed(state: &mut State, generation: u64) {
    if current_request(state, generation) {
        state.compose.catalog_pending = None;
        state.compose.catalog_failed = true;
    }
}

pub(crate) fn catalog_update(
    state: &mut State,
    server: &str,
    update: paseo_protocol::ProvidersSnapshotUpdatePayload,
) {
    let key = CatalogKey::new(server, update.cwd.as_deref());
    let current =
        key == selected_catalog(state) && state.compose.catalog_key.as_ref() == Some(&key);
    let hash = update.snapshot_hash;
    if update.entries.is_empty() && update.compact_snapshot.is_none() {
        let Some(hash) = hash else { return };
        // All inactive keys are stale by construction: ensure_catalog revalidates
        // on every selection using the hash of the body it hydrates.
        if current && state.compose.catalog_hash.as_ref() != Some(&hash) && state.is_connected() {
            request_catalog(state);
        }
        return;
    }
    let entries = match update.compact_snapshot {
        Some(snapshot) => snapshot.expand(),
        None => Ok(update.entries),
    };
    let Ok((disabled, entries)) = entries.and_then(crate::bridge_composer::enabled_entries) else {
        if current {
            state.compose.catalog_failed = true;
        }
        return;
    };
    // A push has no request client to fill omitted lists. Revalidate through the
    // bridge, which can make the model and mode requests independently.
    let catalogs = entries
        .into_iter()
        .map(|mut entry| {
            let mut mode_error = None;
            if entry.status == paseo_protocol::ProviderStatus::Ready {
                if entry.models.is_none() {
                    entry.status = paseo_protocol::ProviderStatus::Loading;
                } else if entry.modes.is_none() {
                    mode_error = Some("mode list pending".into());
                }
            }
            crate::bridge_composer::provider_catalog(entry, mode_error)
        })
        .collect();
    install_catalog(state, key, hash, catalogs, disabled);
}

/// Retry loading or failed providers and draft controls after one to thirty seconds.
pub(crate) fn retry_failed_requests(state: &mut State, seconds: f64, tx: &mut Tx) {
    retry_catalog(state, seconds, tx);
    retry_draft_controls(state, seconds, tx);
}

fn retry_catalog(state: &mut State, seconds: f64, tx: &mut Tx) {
    let wanted = state.compose.catalog_failed
        || state
            .compose
            .catalogs
            .iter()
            .any(ProviderCatalog::needs_retry);
    if !state.live_mode
        || !wanted
        || state.compose.catalog_pending.is_some()
        || !state.is_connected()
    {
        state.compose.catalog_retry.at = None;
        return;
    }
    if !state.compose.catalog_retry.due(seconds, tx) {
        return;
    }
    request_catalog(state);
}

fn retry_draft_controls(state: &mut State, seconds: f64, tx: &mut Tx) {
    if !state.live_mode || !state.compose.draft_controls_failed || !state.is_connected() {
        state.compose.draft_controls_retry.at = None;
        return;
    }
    if !state.compose.draft_controls_retry.due(seconds, tx) {
        return;
    }
    state.compose.draft_controls_failed = false;
    ensure_draft_controls(state);
}

/// The connection dropped: nothing in flight will be answered.
pub(crate) fn fail_in_flight(state: &mut State, reason: &str) {
    state.compose.profiles.clear();
    state.compose.host_profiles.clear();
    state.compose.switch_edits.clear();
    state.compose.cancelling.clear();
    state.compose.cancelling_remote.clear();
    state.compose.completion = Default::default();
    state
        .compose
        .retry_images
        .extend(state.compose.fetching_images.drain());
    let reverted = !state.compose.overlays.is_empty();
    state.compose.overlays.clear();
    state.compose.drop_hover = false;
    state.compose.drop_hover_pane = None;
    if state.live_mode {
        state.compose.catalog_revalidate = true;
        if matches!(
            state.open_menu,
            Some(ShellMenu::ComposerModel | ShellMenu::ComposerThinking)
        ) {
            state.open_menu = None;
        }
    }
    state.compose.catalog_pending = None;
    state.compose.catalog_failed = false;
    state.compose.catalog_retry.reset();
    state.compose.draft_controls_failed = false;
    state.compose.draft_controls_retry.reset();
    for draft in state.compose.drafts.values_mut() {
        draft.controls_model = None;
        draft.controls_loaded = None;
    }
    // A send the daemon never answered goes back into its composer, as a failed one does
    // (several to one composer all come back, oldest first). An accepted send's pending row
    // goes: the next connection reads the timeline again.
    let pending: Vec<u64> = state.compose.pending_sends.keys().copied().collect();
    for send_id in pending {
        restore_pending_send(state, send_id);
    }
    for attachments in state.compose.attachments.values_mut() {
        for attachment in attachments.iter_mut() {
            if let AttachmentKind::File { status, .. } = &mut attachment.kind
                && matches!(status, UploadStatus::Uploading(_))
            {
                *status = UploadStatus::Waiting;
            }
        }
    }
    let lost = std::mem::take(&mut state.compose.creating);
    let lost_any = !lost.is_empty();
    for (key, creation) in lost {
        restore_creation(state, &key, creation);
    }
    if lost_any {
        state.reconcile_workspace_tabs();
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), FAILED_TO_CREATE_AGENT).to_owned(),
            message: trf(
                state.settings.lang(),
                "デーモンとの接続が切れました: {0}",
                &[reason],
            ),
        });
    } else if reverted {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "設定を変更できませんでした").to_owned(),
            message: trf(
                state.settings.lang(),
                "デーモンとの接続が切れました: {0}",
                &[reason],
            ),
        });
    }
}

// --- Attachments -------------------------------------------------------------------------

/// The MIME type the composer gives a file, from its extension.
pub fn mime_for_path(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "txt" | "md" | "log" | "rs" | "ts" | "tsx" | "js" | "py" | "toml" | "yaml" | "yml"
        | "sh" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn is_image_mime(mime: &str) -> bool {
    supports_inline(mime) || matches!(mime, "image/bmp" | "image/tiff")
}

pub(crate) enum ImageDelivery {
    Inline,
    Upload(Option<paseo_protocol::UploadedFileRole>),
}

pub(crate) fn image_delivery(mime: &str, uploaded_images: bool) -> ImageDelivery {
    if uploaded_images {
        ImageDelivery::Upload(Some(paseo_protocol::UploadedFileRole::Image))
    } else if supports_inline(mime) {
        ImageDelivery::Inline
    } else {
        ImageDelivery::Upload(None)
    }
}

fn supports_inline(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// `12 KB`, as the attachment pill's subtitle shows a size.
pub fn format_bytes(size: u64) -> String {
    const KIB: f64 = 1024.0;
    let size_f = size as f64;
    if size_f < KIB {
        format!("{size} B")
    } else if size_f < KIB * KIB {
        format!("{:.1} KB", size_f / KIB)
    } else {
        format!("{:.1} MB", size_f / (KIB * KIB))
    }
}

/// Upstream's context window figures: `12k`, `1m`.
pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        let text = format!("{millions:.1}");
        format!("{}m", text.trim_end_matches(".0"))
    } else if tokens >= 1_000 {
        format!("{}k", (tokens as f64 / 1_000.0).round() as u64)
    } else {
        tokens.to_string()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Whether the selected composer takes files now (a file drag over it shows the drop backdrop).
pub(crate) fn accepts_files(state: &State) -> bool {
    state
        .selected_composer_key()
        .is_some_and(|key| !state.compose.creating.contains_key(&key))
}

/// Whether an unfocused pane's composer owner takes files now.
pub(crate) fn accepts_files_for(state: &State, key: &ComposerDraftKey) -> bool {
    !state.compose.creating.contains_key(key)
}

/// Adds picked, dropped or pasted files to the selected composer.
pub(crate) fn add_paths(state: &mut State, paths: &[PathBuf]) {
    let Some(key) = state.selected_composer_key() else {
        return;
    };
    add_paths_to(state, key, paths, false);
}

/// Adds dropped files to an unfocused pane's own composer owner.
pub(crate) fn add_paths_for(state: &mut State, key: ComposerDraftKey, paths: &[PathBuf]) {
    add_paths_to(state, key, paths, false);
}

fn add_paths_to(state: &mut State, key: ComposerDraftKey, paths: &[PathBuf], images_only: bool) {
    // A draft whose agent is being created keeps the attachments it was sent with: the
    // creation clears them, so anything added now would be lost.
    if state.compose.creating.contains_key(&key) {
        return;
    }
    for path in paths {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                state.visible_error = Some(VisibleError {
                    title: tr(state.settings.lang(), "ファイルを添付できませんでした").to_owned(),
                    message: trf(
                        state.settings.lang(),
                        "{0}はファイルではありません",
                        &[&path.to_string_lossy()],
                    ),
                });
                continue;
            }
            Err(error) => {
                state.visible_error = Some(VisibleError {
                    title: tr(state.settings.lang(), "ファイルを添付できませんでした").to_owned(),
                    message: trf(
                        state.settings.lang(),
                        "{0}：{1}",
                        &[&path.to_string_lossy(), &error.to_string()],
                    ),
                });
                continue;
            }
        };
        let size = metadata.len();
        if size > MAX_ATTACHMENT_BYTES {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "ファイルを添付できませんでした").to_owned(),
                message: trf(
                    state.settings.lang(),
                    "{0}が大きすぎます（最大50 MB）",
                    &[&file_name(path)],
                ),
            });
            continue;
        }
        let mime_type = mime_for_path(path);
        if is_image_mime(mime_type) {
            let bytes: Arc<[u8]> = match std::fs::read(path) {
                Ok(bytes) => bytes.into(),
                Err(error) => {
                    state.visible_error = Some(VisibleError {
                        title: tr(state.settings.lang(), "ファイルを添付できませんでした")
                            .to_owned(),
                        message: trf(
                            state.settings.lang(),
                            "{0}：{1}",
                            &[&path.to_string_lossy(), &error.to_string()],
                        ),
                    });
                    continue;
                }
            };
            let id = state.compose.next_attachment_id();
            let image = state.compose.image_cache.load_scaled(
                bytes.clone(),
                THUMBNAIL_POINTS,
                THUMBNAIL_SCALE,
            );
            state.compose.thumbnails.insert(
                id,
                Thumbnail {
                    pixels: image.pixels().clone(),
                    failure_reported: false,
                    fallback: false,
                    failed_at: None,
                    image: Some(image),
                },
            );
            push_attachment(
                state,
                &key,
                ComposerAttachment {
                    id,
                    name: file_name(path),
                    size,
                    mime_type: mime_type.to_owned(),
                    kind: AttachmentKind::Image(ComposerImage {
                        mime_type: mime_type.to_owned(),
                        source: ImageSource::File {
                            name: file_name(path),
                            bytes,
                        },
                    }),
                },
            );
        } else if images_only {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "画像を添付できませんでした").to_owned(),
                message: trf(
                    state.settings.lang(),
                    "{0}はPNG、JPEG、GIF、WebP、BMP、TIFF形式の画像ではありません",
                    &[&file_name(path)],
                ),
            });
        } else {
            add_file(state, &key, path, size, mime_type);
        }
    }
}

pub(crate) fn attach_workspace_file(
    state: &mut State,
    key: &ComposerDraftKey,
    path: &str,
    selection: WorkspaceFileSelection,
) {
    let attachment =
        ComposerAttachment::workspace_file(state.compose.next_attachment_id(), path, selection);
    if !state
        .compose
        .attachments
        .get(key)
        .is_some_and(|items| items.iter().any(|item| item.kind == attachment.kind))
    {
        push_attachment(state, key, attachment);
    }
}

/// Attaches text another part of the app collected. `source_id` replaces what it attached before.
pub(crate) fn attach_text(
    state: &mut State,
    key: &ComposerDraftKey,
    source_id: String,
    title: String,
    text: String,
) {
    let attachment = ComposerAttachment {
        id: state.compose.next_attachment_id(),
        name: title.clone(),
        size: text.len() as u64,
        mime_type: "text/plain".into(),
        kind: AttachmentKind::Restored {
            value: Box::new(AgentAttachment::Text {
                mime_type: paseo_protocol::TextMime,
                context_kind: None,
                title: paseo_protocol::OptionalNullable::Value(title),
                text,
                external_resource: None,
            }),
            source_id: Some(source_id.clone()),
            subtitle: None,
        },
    };
    if let Some(attachments) = state.compose.attachments.get_mut(key) {
        attachments.retain(|attached| {
            !matches!(&attached.kind, AttachmentKind::Restored { source_id: Some(id), .. }
                if *id == source_id)
        });
    }
    push_attachment(state, key, attachment);
}

/// Makes the selected workspace's composers carry `review` as their only review: the selected
/// one gains it, the others follow what they already have. Nothing is attached while a message
/// carrying `source` is on its way.
pub(crate) fn sync_review_attachment(
    state: &mut State,
    source: &str,
    review: Option<AgentAttachment>,
) {
    let carries = |attachment: &ComposerAttachment| {
        matches!(&attachment.kind, AttachmentKind::Restored { source_id: Some(id), .. }
            if id == source)
    };
    let in_flight = state
        .compose
        .pending_sends
        .values()
        .filter(|send| !send.accepted)
        .flat_map(|send| &send.attachments)
        .chain(
            state
                .compose
                .creating
                .values()
                .flat_map(|creation| &creation.attachments),
        )
        .any(carries);
    let review = review.filter(|_| !in_flight);
    let selected = state.selected_composer_key();
    let workspace_id = state.selected_workspace.clone();
    for (key, attachments) in &mut state.compose.attachments {
        if key.is_remote()
            || key.workspace_id != workspace_id
            || state.compose.creating.contains_key(key)
        {
            continue;
        }
        attachments.retain(|attachment| {
            let AttachmentKind::Restored {
                value,
                source_id: Some(id),
                ..
            } = &attachment.kind
            else {
                return true;
            };
            !id.starts_with(crate::review::SOURCE_PREFIX)
                || (id == source && review.as_ref() == Some(&**value))
        });
    }
    state
        .compose
        .attachments
        .retain(|_, attachments| !attachments.is_empty());
    let (Some(review), Some(key)) = (review, selected) else {
        return;
    };
    // The new-workspace form borrows the selected workspace's id, but its agent works elsewhere.
    let elsewhere = matches!(
        state.active_tab,
        ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
    );
    if elsewhere
        || key.is_remote()
        || key.chat.is_some()
        || key.workspace_id != workspace_id
        || state.compose.creating.contains_key(&key)
        || state
            .compose
            .attachments
            .get(&key)
            .is_some_and(|attachments| attachments.iter().any(carries))
    {
        return;
    }
    let id = state.compose.next_attachment_id();
    let attachment = ComposerAttachment::from_wire(id, review, Some(source.to_owned()));
    push_attachment(state, &key, attachment);
}

fn push_attachment(state: &mut State, key: &ComposerDraftKey, attachment: ComposerAttachment) {
    state
        .compose
        .attachments
        .entry(key.clone())
        .or_default()
        .push(attachment);
}

fn start_upload(
    lang: Lang,
    commands: Option<&Sender<BridgeCommand>>,
    server_id: Option<&str>,
    attempt: u64,
    path: &Path,
    name: &str,
    mime_type: &str,
) -> UploadStatus {
    let command = match server_id {
        Some(server_id) => BridgeCommand::UploadRemoteFile {
            server_id: server_id.to_owned(),
            attachment_id: attempt,
            path: path.to_path_buf(),
            file_name: name.to_owned(),
            mime_type: mime_type.to_owned(),
        },
        None => BridgeCommand::UploadFile {
            attachment_id: attempt,
            path: path.to_path_buf(),
            file_name: name.to_owned(),
            mime_type: mime_type.to_owned(),
        },
    };
    if commands.is_some_and(|commands| commands.send(command).is_ok()) {
        UploadStatus::Uploading(attempt)
    } else {
        UploadStatus::Failed(tr(lang, "デーモンブリッジを利用できません").to_owned())
    }
}

/// The daemon cannot resume a partial upload. Each retry reopens and validates
/// the local file and sends it with a new wire request id.
pub(crate) fn retry_uploads(state: &mut State) {
    let keys: Vec<ComposerDraftKey> = state.compose.attachments.keys().cloned().collect();
    for key in keys {
        let server_id = key.server_id.clone();
        let next = &mut state.compose.next_attachment_id;
        for attachment in state
            .compose
            .attachments
            .get_mut(&key)
            .into_iter()
            .flatten()
        {
            if let AttachmentKind::File { path, status } = &mut attachment.kind
                && *status == UploadStatus::Waiting
            {
                *status = start_upload(
                    state.settings.lang(),
                    state.bridge_commands.as_ref(),
                    server_id.as_deref(),
                    *next,
                    path,
                    &attachment.name,
                    &attachment.mime_type,
                );
                *next += 1;
            }
        }
    }
}

/// Starts a file's upload (`file.upload.request`); mock mode stores it at once.
fn add_file(state: &mut State, key: &ComposerDraftKey, path: &Path, size: u64, mime_type: &str) {
    let id = state.compose.next_attachment_id();
    let name = file_name(path);
    let status = if state.live_mode && !state.is_connected() {
        UploadStatus::Waiting
    } else if state.live_mode {
        start_upload(
            state.settings.lang(),
            state.bridge_commands.as_ref(),
            key.server_id.as_deref(),
            id,
            path,
            &name,
            mime_type,
        )
    } else {
        UploadStatus::Uploaded(UploadedFile {
            id: format!("upload_mock_{id}"),
            file_name: name.clone(),
            mime_type: mime_type.to_owned(),
            size,
            path: format!("/mock/uploads/upload_mock_{id}/{name}"),
        })
    };
    push_attachment(
        state,
        key,
        ComposerAttachment {
            id,
            name,
            size,
            mime_type: mime_type.to_owned(),
            kind: AttachmentKind::File {
                path: path.to_path_buf(),
                status,
            },
        },
    );
}

/// Adds pasted image bytes as an image attachment.
pub(crate) fn add_image_bytes(state: &mut State, bytes: Arc<[u8]>) {
    let Some(key) = state
        .selected_composer_key()
        .filter(|key| !state.compose.creating.contains_key(key))
    else {
        return;
    };
    let (name, mime) = match bytes.as_ref() {
        [b'B', b'M', ..] => ("image.bmp", "image/bmp"),
        [b'I', b'I', 42 | 43, 0, ..] | [b'M', b'M', 0, 42 | 43, ..] => ("image.tiff", "image/tiff"),
        _ => ("image.png", "image/png"),
    };
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "画像を添付できませんでした").to_owned(),
            message: trf(
                state.settings.lang(),
                "{0}が大きすぎます（最大50 MB）",
                &[name],
            ),
        });
        return;
    }
    let id = state.compose.next_attachment_id();
    let image =
        state
            .compose
            .image_cache
            .load_scaled(bytes.clone(), THUMBNAIL_POINTS, THUMBNAIL_SCALE);
    state.compose.thumbnails.insert(
        id,
        Thumbnail {
            pixels: image.pixels().clone(),
            failure_reported: false,
            fallback: false,
            failed_at: None,
            image: Some(image),
        },
    );
    push_attachment(
        state,
        &key,
        ComposerAttachment {
            id,
            name: name.to_owned(),
            size: bytes.len() as u64,
            mime_type: mime.to_owned(),
            kind: AttachmentKind::Image(ComposerImage {
                mime_type: mime.to_owned(),
                source: ImageSource::Bytes(bytes),
            }),
        },
    );
}

/// Adds an image with ready-made RGBA pixels (the scenes' deterministic thumbnails).
pub(crate) fn add_image_with_pixels(
    state: &mut State,
    key: &ComposerDraftKey,
    name: &str,
    png: Arc<[u8]>,
    pixels: Pixels,
) {
    let id = state.compose.next_attachment_id();
    state.compose.thumbnails.insert(
        id,
        Thumbnail {
            image: None,
            failure_reported: false,
            fallback: false,
            failed_at: None,
            pixels,
        },
    );
    push_attachment(
        state,
        key,
        ComposerAttachment {
            id,
            name: name.to_owned(),
            size: png.len() as u64,
            mime_type: "image/png".to_owned(),
            kind: AttachmentKind::Image(ComposerImage {
                mime_type: "image/png".to_owned(),
                source: ImageSource::Bytes(png),
            }),
        },
    );
}

/// Keep the original plain text (often already Markdown) if it carries every link.
/// Rune's fragment parser decodes entities and gives us ordered byte ranges without
/// importing the clipboard's other formatting into the plain composer.
fn linked_paste_markdown(plain: &str, html: &str) -> Option<String> {
    let fragment = rune::TextEdit::from_html(html);
    let links = fragment
        .marks()
        .iter()
        .filter_map(|span| span.mark.link_url().map(|href| (span.range(), href)));
    if links.clone().all(|(_, href)| plain.contains(href)) {
        return None;
    }

    let mut linked = String::new();
    let mut cursor = 0;
    for (range, href) in links {
        linked.push_str(&fragment.text[cursor..range.start]);
        linked.push('[');
        for ch in fragment.text[range.clone()].chars() {
            if matches!(ch, '[' | ']' | '\\') {
                linked.push('\\');
            }
            linked.push(ch);
        }
        linked.push_str("](");
        if href.contains(['(', ')', '<', '>', '\\']) || href.contains(char::is_whitespace) {
            linked.push('<');
            for ch in href.chars() {
                match ch {
                    '\n' => linked.push_str("%0A"),
                    '\r' => linked.push_str("%0D"),
                    '<' | '>' | '\\' => {
                        linked.push('\\');
                        linked.push(ch);
                    }
                    _ => linked.push(ch),
                }
            }
            linked.push('>');
        } else {
            linked.push_str(href);
        }
        linked.push(')');
        cursor = range.end;
    }
    linked.push_str(&fragment.text[cursor..]);

    // A <br> stays a single newline. Separate paragraphs with a blank line.
    let mut markdown = String::with_capacity(linked.len());
    for (i, line) in linked.split('\n').enumerate() {
        if i > 0 {
            markdown.push('\n');
            if fragment.soft_breaks().binary_search(&(i as u32)).is_err() {
                markdown.push('\n');
            }
        }
        markdown.push_str(line);
    }
    Some(markdown)
}

/// Images and files take priority over any HTML or plain text on the clipboard.
pub(crate) fn paste(state: &mut State, content: &ClipboardContent, _tx: &mut Tx) -> bool {
    // A chat of only a text box takes text, as it is.
    if state
        .chat_composer_key()
        .is_some_and(|key| state.chats.plain(&key))
    {
        return false;
    }
    if let Some(image) = content.image() {
        let png: Arc<[u8]> = Arc::from(image.png());
        add_image_bytes(state, png);
        return true;
    }
    if !content.files().is_empty() {
        let files = content.files().to_vec();
        add_paths(state, &files);
        return true;
    }
    if let Some(markdown) = content
        .html()
        .and_then(|html| linked_paste_markdown(content.text(), html))
    {
        state.selected_composer_mut().paste(&markdown);
        return true;
    }
    false
}

/// Pastes into `owner`'s composer, activating its pane first; a paste from another pane's
/// input is consumed without touching the selected composer when that is not possible.
pub(crate) fn paste_for(
    state: &mut State,
    owner: &ComposerDraftKey,
    content: &ClipboardContent,
    tx: &mut Tx,
) -> bool {
    if !state.composer_is_selected(owner) && !state.activate_composer_owner(owner) {
        return true;
    }
    paste(state, content, tx)
}

pub(crate) fn remove_attachment(state: &mut State, id: u64) {
    let mut removed = None;
    for (key, attachments) in &mut state.compose.attachments {
        if state.compose.creating.contains_key(key) {
            continue;
        }
        if let Some(index) = attachments.iter().position(|a| a.id == id) {
            removed = Some(attachments.remove(index));
        }
    }
    let Some(removed) = removed else {
        return;
    };
    state
        .compose
        .attachments
        .retain(|_, attachments| !attachments.is_empty());
    state.compose.thumbnails.remove(&id);
    crate::review::removed(state, &removed);
}

/// The daemon answered an upload.
pub(crate) fn upload_finished(state: &mut State, id: u64, result: Result<UploadedFile, String>) {
    for attachment in state.compose.attachments.values_mut().flatten() {
        if let AttachmentKind::File { status, .. } = &mut attachment.kind
            && *status == UploadStatus::Uploading(id)
        {
            *status = match result {
                Ok(file) => UploadStatus::Uploaded(file),
                Err(message) => {
                    state.visible_error = Some(VisibleError {
                        title: tr(
                            state.settings.lang(),
                            "ファイルをアップロードできませんでした",
                        )
                        .to_owned(),
                        message: format!("{}: {message}", attachment.name),
                    });
                    UploadStatus::Failed(message)
                }
            };
            return;
        }
    }
}

/// Opens the native Open panel for the selected composer; the pick arrives through
/// [`drain_picked_files`]. Outside the live app it only records the request.
pub(crate) fn open_file_picker(state: &mut State, images_only: bool) {
    let lang = state.settings.lang();
    state.open_menu = None;
    let Some(key) = state.selected_composer_key() else {
        return;
    };
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::AttachmentPickerRequested { images_only });
        return;
    }
    let sender = state.compose.picked_sender.clone();
    let waker = state.compose.waker.clone();
    let picker = state.compose.picker_override.clone();
    if let Err(message) = spawn_picker(lang, key, images_only, sender, waker, picker) {
        state.visible_error = Some(VisibleError {
            title: tr(lang, "ファイルを選択できませんでした").to_owned(),
            message,
        });
    }
}

fn native_picker(lang: Lang, images_only: bool) -> Option<Vec<PathBuf>> {
    let mut dialog = rfd::FileDialog::new().set_title(if images_only {
        tr(lang, "画像を追加")
    } else {
        tr(lang, "ファイルをアップロード")
    });
    if images_only {
        dialog = dialog.add_filter(tr(lang, "画像"), &IMAGE_EXTENSIONS);
    }
    dialog.pick_files()
}

/// The system's dialog through rfd, off the UI thread: only this picker thread waits for it.
fn spawn_picker(
    lang: Lang,
    key: ComposerDraftKey,
    images_only: bool,
    sender: Sender<PickedFiles>,
    waker: Option<Waker>,
    picker: Option<FilePicker>,
) -> Result<(), String> {
    let picker =
        picker.unwrap_or_else(|| Arc::new(move |images_only| native_picker(lang, images_only)));
    std::thread::Builder::new()
        .name("paseo-file-picker".to_owned())
        .spawn(move || {
            if let Some(paths) = picker(images_only)
                && !paths.is_empty()
                && sender
                    .send(PickedFiles {
                        key,
                        images_only,
                        paths,
                    })
                    .is_ok()
                && let Some(waker) = waker
            {
                waker();
            }
        })
        .map(|_| ())
        .map_err(|error| {
            trf(
                lang,
                "ファイル選択スレッドを開始できませんでした: {0}",
                &[&error.to_string()],
            )
        })
}

/// Live poll hook for asynchronous composer pickers. A wake alone does not
/// invalidate Rune's cached view, so report each completed branch query once.
pub(crate) fn drain_picked_files(state: &mut State) -> bool {
    let mut picked = Vec::new();
    while let Ok(files) = state.compose.picked.try_recv() {
        picked.push(files);
    }
    let mut changed = !picked.is_empty();
    for (key, inputs) in &mut state.compose.branches {
        if let Some(result) = inputs.default_pending.as_ref().and_then(|slot| slot.get()) {
            if let Ok(base) = result
                && let Some(form) = state
                    .compose
                    .drafts
                    .get_mut(key)
                    .and_then(|d| d.fork.as_mut()?.new_workspace.as_mut())
            {
                form.worktree.default_ref.clone_from(base);
            }
            inputs.default_pending = None;
            changed = true;
        }
        if inputs.pr_pending && inputs.prs.get().is_some() {
            inputs.pr_pending = false;
            changed = true;
        }
        if inputs.suggestions_pending && inputs.suggestions.get().is_some() {
            inputs.suggestions_pending = false;
            changed = true;
        }
        if inputs.validation_pending && inputs.validation.get().is_some() {
            inputs.validation_pending = false;
            changed = true;
        }
    }
    for files in picked {
        add_paths_to(state, files.key, &files.paths, files.images_only);
    }
    changed
}

// --- Sending -----------------------------------------------------------------------------

impl From<UploadedFile> for AgentAttachment {
    fn from(file: UploadedFile) -> Self {
        Self::UploadedFile {
            id: file.id,
            file_name: file.file_name,
            mime_type: file.mime_type,
            size: file.size,
            path: file.path,
            role: None,
        }
    }
}

/// Both creation and send prepare images separately from wire-ready attachments.
pub(crate) fn outgoing_attachments(
    attachments: &[ComposerAttachment],
) -> (Vec<ComposerImage>, Vec<AgentAttachment>) {
    let mut images = Vec::new();
    let mut ready = Vec::new();
    for attachment in attachments {
        match &attachment.kind {
            AttachmentKind::WorkspaceFile { path, selection } => {
                ready.push(resources::workspace_file_wire(
                    &attachment.name,
                    path,
                    *selection,
                ));
            }
            AttachmentKind::Image(image) => images.push(image.clone()),
            AttachmentKind::File {
                status: UploadStatus::Uploaded(file),
                ..
            } => ready.push(file.clone().into()),
            AttachmentKind::Restored { value, .. } => ready.push((**value).clone()),
            AttachmentKind::File { .. } => {}
        }
    }
    (images, ready)
}

/// Whether the selected composer has something to send and nothing still uploading.
pub(crate) fn can_send(state: &State) -> bool {
    let Some(key) = state.selected_composer_key() else {
        return false;
    };
    if !state.is_connected() || state.compose.creating.contains_key(&key) {
        return false;
    }
    if key.is_remote() {
        let Some(view) = state.remote_agent.as_ref() else {
            return false;
        };
        if view.sending {
            return false;
        }
        let attachments = state.compose.attachments.get(&key);
        if attachments.is_some_and(|attachments| {
            attachments
                .iter()
                .any(|attachment| attachment.is_uploading() || attachment.failed().is_some())
        }) {
            return false;
        }
        return !state.composer.text.trim().is_empty()
            || attachments.is_some_and(|list| !list.is_empty());
    }
    if let Some(form) = state
        .compose
        .drafts
        .get(&key)
        .and_then(|draft| draft.fork.as_ref()?.new_workspace.as_ref())
        && form.isolation == WorkspaceIsolation::Worktree
    {
        let inputs = state.compose.branches.get(&key);
        if form.worktree.selected_ref.is_none()
            && (form.worktree.checkout || inputs.is_some_and(|i| i.default_pending.is_some()))
        {
            return false;
        }
        if !form.worktree.checkout
            && !form.worktree.branch_name.is_empty()
            && !matches!(inputs.and_then(|i| i.validation.get()), Some(Ok(())))
        {
            return false;
        }
    }
    let attachments = state.compose.attachments.get(&key);
    if attachments.is_some_and(|attachments| {
        attachments
            .iter()
            .any(|attachment| attachment.is_uploading() || attachment.failed().is_some())
    }) {
        return false;
    }
    !state.composer.text.trim().is_empty()
        || attachments.is_some_and(|list| !list.is_empty())
        || state
            .compose
            .drafts
            .get(&key)
            .and_then(|draft| draft.fork.as_ref())
            .is_some_and(|fork| fork.history.is_some())
}

pub(crate) fn can_expand(width: f32, read_only: bool, overlay: bool, lines: usize) -> bool {
    width < 600.0 && !read_only && !overlay && lines > 2
}

pub(crate) fn exit_fullscreen(state: &mut State) -> bool {
    std::mem::take(&mut state.compose.fullscreen)
}

/// Sends a message to the selected agent or creates a new agent from a draft.
pub(crate) fn submit(state: &mut State, tx: &mut Tx) {
    submit_with_action(state, tx, false);
}

pub(crate) fn submit_modified(state: &mut State, tx: &mut Tx) {
    let alternate = state.settings.send_shortcut == crate::preferences::SendShortcut::Enter;
    submit_with_action(state, tx, alternate);
}

fn send_behavior(state: &State, agent: &AgentSession, alternate: bool) -> SendBehavior {
    send_behavior_for_host(state, None, agent, &agent.pending_permissions, alternate)
}

/// The active-turn behavior for a composer on `server_id` (the local host when `None`),
/// applying the same queue decision as the local send path.
pub(crate) fn send_behavior_for_host(
    state: &State,
    server_id: Option<&str>,
    agent: &AgentSession,
    pending_permissions: &crate::state::PendingPermissions,
    alternate: bool,
) -> SendBehavior {
    use crate::preferences::SendBehavior as Preference;

    let supported = state.supports_agent_message_queue_for(server_id);
    // resolveActiveSendBehavior: a parked turn needs interrupt even on legacy hosts.
    let active = match state.settings.send_behavior {
        Preference::Queue if !pending_permissions.is_empty() => Preference::Interrupt,
        Preference::Queue if !supported => Preference::Steer,
        behavior => behavior,
    };
    if supported && agent.status.can_interrupt() && ((active == Preference::Queue) != alternate) {
        return SendBehavior::Queue;
    }
    match active {
        Preference::Steer => SendBehavior::Steer,
        Preference::Queue | Preference::Interrupt => SendBehavior::Interrupt,
    }
}

/// Leaves the composer empty after a command that runs in the app.
pub(crate) fn command_taken(state: &mut State, key: &ComposerDraftKey) {
    exit_fullscreen(state);
    state.compose.completion.close();
    state.clear_composer_draft(key);
    state.compose.restored.remove(key);
    state.compose.notices.remove(&key.queue_key());
}

pub(crate) fn run_client_command(
    state: &mut State,
    key: &ComposerDraftKey,
    command: crate::completion::ClientCommand,
) -> bool {
    if key.is_draft()
        || key.is_remote()
        || state
            .compose
            .attachments
            .get(key)
            .is_some_and(|list| !list.is_empty())
    {
        return false;
    }
    let Some(agent) = state.composer_agent() else {
        return false;
    };
    let config =
        matches!(command, crate::completion::ClientCommand::Clear).then(|| agent.config.clone());
    command_taken(state, key);
    if !crate::tab_menu::archive_agent_tab(state, &key.agent_id) {
        return true;
    }
    if let Some(config) = config {
        open_agent_draft(state, &key.workspace_id, config, None, false);
    }
    true
}

fn submit_with_action(state: &mut State, tx: &mut Tx, alternate: bool) {
    state.sync_composer_owner();
    if !can_send(state) {
        return;
    }
    let Some(key) = state.selected_composer_key() else {
        return;
    };
    if key.is_remote() {
        state.send_remote_message_action(alternate);
        return;
    }
    let plain = state.chats.plain(&key);
    if !plain
        && let Some(command) = state
            .composer
            .text
            .trim()
            .strip_prefix('/')
            .and_then(crate::completion::client_command)
        && run_client_command(state, &key, command)
    {
        return;
    }
    let text = state.composer.text.clone();
    if !plain && crate::completion::run_plugin_command(state, &key, &text) {
        return;
    }
    exit_fullscreen(state);
    let text = state.composer.text.trim();
    let list = state
        .compose
        .attachments
        .get(&key)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = if state.live_mode {
        text.to_owned()
    } else {
        prompt_display(text, list).0
    };
    let (images, attachments) = outgoing_attachments(list);
    state.compose.notices.remove(&key.queue_key());
    if key.is_draft() {
        create_agent(state, tx, key, text, images, attachments);
    } else {
        crate::notifications::acknowledge(state);
        send_message(state, tx, key, text, images, attachments, alternate);
    }
}

fn send_message(
    state: &mut State,
    tx: &mut Tx,
    key: ComposerDraftKey,
    text: String,
    images: Vec<ComposerImage>,
    attachments: Vec<AgentAttachment>,
    alternate: bool,
) {
    let Some(agent) = state.composer_agent() else {
        return;
    };
    let agent_id = agent.id.clone();
    if state.live_mode {
        let mut behavior = send_behavior(state, agent, alternate);
        let switch = provider_switch::outgoing(state, &key).map(Box::new);
        // A provider switch never cuts into the running turn.
        let running = agent.status.can_interrupt();
        // What follows a switch on its way must not overtake it.
        let following = provider_switch::in_flight(state, &key);
        if state.queue_supported && (following || (switch.is_some() && running)) {
            behavior = SendBehavior::Queue;
        }
        let send_id = state.compose.next_send_id();
        let attachment_ids: Vec<u64> = state
            .compose
            .attachments
            .get(&key)
            .map(|list| list.iter().map(|attachment| attachment.id).collect())
            .unwrap_or_default();
        // A failed message sent again unchanged keeps its id (once).
        let reused = state
            .compose
            .resends
            .remove(&key)
            .filter(|resend| {
                resend.text == text
                    && resend.attachment_ids == attachment_ids
                    && resend.switch == switch
            })
            .map(|resend| resend.message_id);
        let reused_id = reused.is_some();
        let message_id = reused.unwrap_or_else(client_message_id);
        let dispatch = SendDispatch::default();
        if behavior == SendBehavior::Queue {
            state.queues.entry(agent_id.clone()).or_default().enqueue(
                &message_id,
                &text,
                &images,
                &attachments,
                switch.as_deref(),
            );
        }
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::SendMessage(Box::new(OutgoingMessage {
                    send_id: Some(send_id),
                    dispatch: dispatch.clone(),
                    message_id: message_id.clone(),
                    agent_id: agent_id.clone(),
                    text: text.clone(),
                    switch: switch.clone(),
                    behavior,
                    images,
                    attachments,
                })))
                .is_ok()
        });
        if sent {
            // Cleared at once, as upstream does, but kept until the daemon accepts the message
            // so a failed send can put it back. Only direct sends show a pending row. The
            // attachments leave the composer before it is cleared, keeping their thumbnails.
            let attachments = state.compose.attachments.remove(&key).unwrap_or_default();
            state.clear_composer_draft(&key);
            state.compose.restored.remove(&key);
            if switch.is_some() {
                provider_switch::dispatched(state, &key);
            }
            state.compose.pending_sends.insert(
                send_id,
                PendingSend {
                    key,
                    agent_id,
                    dispatch,
                    sent_id: message_id,
                    text,
                    attachments,
                    switch,
                    reused_id,
                    queued: behavior == SendBehavior::Queue,
                    queue_subscription_interrupted: false,
                    accepted: false,
                },
            );
            if behavior != SendBehavior::Queue {
                tx.scroll_to_bottom(state.composer_scroll_key());
            }
        } else {
            if behavior == SendBehavior::Queue
                && let Some(queue) = state.queues.get_mut(&agent_id)
            {
                queue.rollback_enqueue(&message_id);
            }
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), FAILED_TO_SEND).to_owned(),
                message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
            });
        }
        return;
    }

    let workspace_id = key.workspace_id.clone();
    state
        .outgoing_actions
        .push(MockOutgoingAction::PromptSubmitted {
            workspace_id: workspace_id.clone(),
            agent_id: agent_id.clone(),
            prompt: text.clone(),
        });
    state.append_selected_entry(TimelineKind::User, "You", text, false);
    state.append_selected_entry(
        TimelineKind::System,
        "System",
        "Prompt recorded in deterministic mock state; it was not sent to a daemon.".to_owned(),
        false,
    );
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Streaming);
    state.append_streaming_mock_reply(State::MOCK_PROMPT_REPLY);
    state.clear_composer_draft(&key);
    tx.scroll_to_bottom(state.composer_scroll_key());
}

fn create_agent(
    state: &mut State,
    tx: &mut Tx,
    key: ComposerDraftKey,
    prompt: String,
    images: Vec<ComposerImage>,
    attachments: Vec<AgentAttachment>,
) {
    let Some(view) = controls_view(state) else {
        return;
    };
    let draft = state.compose.drafts.get(&key);
    let fork = draft.and_then(|draft| draft.fork.clone());
    let Some(cwd) = fork.as_ref().map(|fork| fork.cwd.clone()).or_else(|| {
        state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == key.workspace_id)
            .map(|workspace| workspace.path.clone())
    }) else {
        return;
    };
    let mut request = NewAgentRequest {
        provider: view.provider.clone(),
        workspace_id: key.workspace_id.clone(),
        draft_id: key.agent_id.clone(),
        agent_id: String::new(),
        cwd,
        model: view.model_id.clone(),
        mode_id: view.mode_id.clone(),
        thinking_option_id: view.thinking_id.clone(),
        system_prompt: draft.and_then(|draft| draft.profile_system_prompt.clone()),
        options: draft
            .map(|d| d.draft_creation_options(&view.toggles))
            .unwrap_or_default(),
        metadata: draft.map(|d| d.metadata.clone()).unwrap_or_default(),
        prompt,
        images,
        attachments,
    };
    if state.live_mode {
        // The bridge puts these over the fork's options: say which of those were taken back.
        for key in fork.iter().flat_map(|setup| setup.options.keys()) {
            request
                .options
                .entry(key.clone())
                .or_insert(serde_json::Value::Null);
        }
        let attachment_ids: Vec<u64> = state
            .compose
            .attachments
            .get(&key)
            .map(|list| list.iter().map(|attachment| attachment.id).collect())
            .unwrap_or_default();
        let fingerprint = creation_fingerprint(&request, &attachment_ids, fork.as_deref());
        let earlier = state
            .compose
            .creation_ids
            .get(&key)
            .filter(|(sent, _)| *sent == fingerprint)
            .map(|(_, agent_id)| agent_id.clone());
        if let Some(agent_id) = &earlier
            && state
                .workspaces
                .iter()
                .find(|workspace| workspace.id == key.workspace_id)
                .is_some_and(|workspace| workspace.agents.iter().any(|agent| agent.id == *agent_id))
        {
            // The earlier creation went through after all: the draft is that agent.
            agent_created(state, &key.workspace_id, &key.agent_id, agent_id);
            return;
        }
        request.agent_id = earlier.unwrap_or_else(paseo_client::new_request_id);
        state
            .compose
            .creation_ids
            .insert(key.clone(), (fingerprint, request.agent_id.clone()));
        let prompt = request.prompt.clone();
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            let command = match fork {
                Some(setup) => BridgeCommand::CreateForkAgent(Box::new(request), setup),
                None => BridgeCommand::CreateAgent(Box::new(request)),
            };
            commands.send(command).is_ok()
        });
        if sent {
            // Upstream's draft tab clears on submit: the prompt shows as the pending message,
            // and the text and attachments go back should the creation fail.
            let attachments = state.compose.attachments.remove(&key).unwrap_or_default();
            state.clear_composer_draft(&key);
            state.compose.restored.remove(&key);
            state.compose.creating.insert(
                key,
                Creation {
                    prompt,
                    tab_closed: false,
                    attachments,
                },
            );
        } else {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), FAILED_TO_CREATE_AGENT).to_owned(),
                message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
            });
        }
        return;
    }
    if let Some(form) = fork.and_then(|setup| setup.new_workspace) {
        // Use the sidebar's deterministic workspace creation, then fill its new draft.
        let project = form.project;
        if let ActiveTab::Other(tab) = state.active_tab.clone() {
            crate::state::close_workspace_tab(state, &tab);
        }
        crate::sidebar_actions::create_workspace_in_project(state, &project.id, &project.checkout);
        let Some(created) = state
            .selected_composer_key()
            .filter(|draft| draft.workspace_id != key.workspace_id)
        else {
            return;
        };
        request.workspace_id.clone_from(&created.workspace_id);
        if form.isolation == WorkspaceIsolation::Worktree
            && let Some(workspace) = state
                .workspaces
                .iter_mut()
                .find(|ws| ws.id == created.workspace_id)
        {
            workspace.kind = crate::state::WorkspaceKind::Worktree;
            workspace.path = format!("/worktrees/{}", workspace.id);
            workspace.branch = Some(workspace.id.clone());
            request.cwd.clone_from(&workspace.path);
        }
        create_mock_agent(state, tx, created, request, &view);
    } else {
        create_mock_agent(state, tx, key, request, &view);
    }
}

/// What a draft's creation asks for: a draft sent again with the same fingerprint asks for the
/// same agent; an edited one is a new creation (upstream `draftCreationKey`).
fn creation_fingerprint(
    request: &NewAgentRequest,
    attachment_ids: &[u64],
    fork: Option<&ForkSetup>,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    request.workspace_id.hash(&mut hasher);
    request.cwd.hash(&mut hasher);
    request.provider.hash(&mut hasher);
    request.model.hash(&mut hasher);
    request.mode_id.hash(&mut hasher);
    request.thinking_option_id.hash(&mut hasher);
    request.system_prompt.hash(&mut hasher);
    request.options.hash(&mut hasher);
    request.metadata.hash(&mut hasher);
    request.prompt.hash(&mut hasher);
    attachment_ids.hash(&mut hasher);
    if let Some(setup) = fork {
        setup.provider.hash(&mut hasher);
        setup.options.hash(&mut hasher);
        setup.new_workspace.hash(&mut hasher);
        // Include the complete wire attachment, including its metadata, without retaining
        // another copy of the conversation in the retry cache.
        serde_json::to_vec(&setup.history)
            .expect("serializable chat history")
            .hash(&mut hasher);
    }
    hasher.finish()
}

/// Mock mode: the draft becomes a local agent whose reply says it is a mock.
fn create_mock_agent(
    state: &mut State,
    tx: &mut Tx,
    key: ComposerDraftKey,
    request: NewAgentRequest,
    view: &ControlsView,
) {
    let number = state.compose.next_mock_agent;
    state.compose.next_mock_agent += 1;
    let agent_id = format!("agent-new-{number}");
    let title = request
        .prompt
        .lines()
        .next()
        .map(|line| line.chars().take(40).collect::<String>())
        .filter(|line| !line.trim().is_empty())
        .unwrap_or_else(|| tr(state.settings.lang(), "新しいエージェント").to_owned());
    state
        .outgoing_actions
        .push(MockOutgoingAction::AgentCreateRequested {
            workspace_id: request.workspace_id.clone(),
            prompt: request.prompt.clone(),
            model: request.model.clone(),
            mode_id: request.mode_id.clone(),
            thinking_option_id: request.thinking_option_id.clone(),
            options: request.options.clone(),
        });
    let agent = AgentSession {
        id: agent_id.clone(),
        title,
        provider: view.provider_label.clone(),
        config: AgentConfig {
            provider: request.provider.clone(),
            cwd: request.cwd.clone(),
            options: request.options.clone(),
            metadata: request.metadata.clone(),
            model: request.model.clone(),
            runtime_model: None,
            thinking_option_id: request.thinking_option_id.clone(),
            runtime_thinking_option_id: None,
            mode_id: request.mode_id.clone(),
            modes: view.modes.clone(),
            toggles: view.toggles.clone(),
            usage: None,
            ..AgentConfig::default()
        },
        activity_at: "2026-12-11T10:00:00Z".to_owned(),
        ..AgentSession::default()
    };
    let Some(workspace) = state
        .workspaces
        .iter_mut()
        .find(|workspace| workspace.id == request.workspace_id)
    else {
        return;
    };
    workspace.agents.push(agent);
    agent_created(state, &request.workspace_id, &key.agent_id, &agent_id);
    state.append_selected_entry(TimelineKind::User, "You", request.prompt, false);
    state.append_selected_entry(
        TimelineKind::System,
        "System",
        "Agent created in deterministic mock state; it was not sent to a daemon.".to_owned(),
        false,
    );
    state.set_agent_status(&request.workspace_id, &agent_id, AgentStatus::Streaming);
    state.append_streaming_mock_reply(State::MOCK_PROMPT_REPLY);
    tx.scroll_to_bottom(state.timeline_scroll_key());
}

/// Replace a draft in place. Follow it to its agent only if the user is still on that tab.
pub(crate) fn agent_created(state: &mut State, workspace_id: &str, draft_id: &str, agent_id: &str) {
    finish_creation(state, workspace_id, draft_id, workspace_id, agent_id);
}

/// Close the source draft without adding the new workspace's agent to the source tab strip.
pub(crate) fn fork_workspace_created(
    state: &mut State,
    workspace_id: &str,
    draft_id: &str,
    created_workspace_id: &str,
    agent_id: &str,
) {
    finish_creation(
        state,
        workspace_id,
        draft_id,
        created_workspace_id,
        agent_id,
    );
}

fn finish_creation(
    state: &mut State,
    workspace_id: &str,
    draft_id: &str,
    destination: &str,
    agent_id: &str,
) {
    let key = ComposerDraftKey::new(workspace_id, draft_id);
    let creation = state.compose.creating.remove(&key);
    let tab_closed = creation
        .as_ref()
        .is_some_and(|creation| creation.tab_closed);
    if let Some(creation) = creation {
        crate::review::sent(state, workspace_id, &creation.attachments);
        state.compose.record_attachments(
            crate::bridge_composer::initial_message_id(agent_id),
            creation.attachments,
        );
    }
    let draft_tab = key
        .draft_tab_id()
        .map(|id| state.compose.draft_tab(&key, id));
    state.clear_composer_draft(&key);
    state.compose.forget_draft(&key);
    let mut select = !tab_closed;
    match draft_tab {
        // A workspace without agents shows its draft in the agent tab: the user stayed on it
        // unless they opened another tab (or an agent) there meanwhile.
        None => {
            select &= state.selected_workspace == workspace_id
                && state.active_tab == ActiveTab::Agent
                && state.selected_agent().is_none();
        }
        Some(tab) => {
            let active = state.selected_workspace == workspace_id
                && state.active_tab == ActiveTab::Other(tab.clone());
            select &= active;
            let draft = WorkspaceTabSlot::Other(tab);
            if let Some(layout) = state.workspace_tabs.get_mut(workspace_id)
                && layout.panes().any(|(p, _)| p.slots.contains(&draft))
            {
                // A retry may already have opened the agent in a different pane.
                let old_focus = layout.focused_pane_id;
                layout.update_panes(|pane| {
                    if destination != workspace_id {
                        pane.slots.retain(|slot| slot != &draft);
                    } else {
                        pane.slots.retain(|slot| slot.agent_id() != Some(agent_id));
                        if let Some(slot) = pane.slots.iter_mut().find(|slot| **slot == draft) {
                            *slot = WorkspaceTabSlot::PendingAgent(agent_id.to_owned());
                            if pane.selected.as_ref() == Some(&draft) {
                                pane.selected = Some(slot.clone());
                            }
                        }
                    }
                });
                if old_focus != layout.focused_pane_id && workspace_id == state.selected_workspace {
                    state.pane_changed();
                }
            }
            if active {
                state.active_tab = ActiveTab::Agent;
            }
        }
    }
    state.reconcile_workspace_tabs();
    if select {
        state.compose.pending_selection = Some((destination.to_owned(), agent_id.to_owned()));
        select_pending_agent(state);
    }
    state.sync_composer_owner();
}

/// A workspace fork may be waiting for both the workspace and the agent to be listed.
/// An explicit workspace or tab selection cancels the pending selection.
pub(crate) fn select_pending_agent(state: &mut State) {
    let Some((workspace_id, agent_id)) = state.compose.pending_selection.clone() else {
        return;
    };
    let listed = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .is_some_and(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id));
    if listed {
        state.compose.pending_selection = None;
        select_agent(state, &workspace_id, &agent_id);
    }
}

/// The daemon refused to create a draft's agent; the draft gets its text and attachments back.
pub(crate) fn agent_create_failed(
    state: &mut State,
    workspace_id: &str,
    draft_id: &str,
    message: String,
    agent_id_spent: bool,
) {
    let key = ComposerDraftKey::new(workspace_id, draft_id);
    let creation = state.compose.creating.remove(&key);
    if agent_id_spent {
        state.compose.creation_ids.remove(&key);
    }
    if let Some(creation) = creation {
        restore_creation(state, &key, creation);
        state.reconcile_workspace_tabs();
        crate::review::send_settled(state, workspace_id);
    }
    state.visible_error = Some(VisibleError {
        title: tr(state.settings.lang(), FAILED_TO_CREATE_AGENT).to_owned(),
        message: tr(state.settings.lang(), &message).to_owned(),
    });
}

/// A creation failed: its prompt and attachments go back into the draft (whose tab opens again
/// if it was closed meanwhile), unless the user has written or attached something there since.
fn restore_creation(state: &mut State, key: &ComposerDraftKey, creation: Creation) {
    if recover_closed_draft(state, key, &creation) {
        put_back(state, key, creation.prompt, creation.attachments, false);
    } else {
        state.compose.drop_thumbnails(&creation.attachments);
    }
}

/// A creation whose draft tab was closed meanwhile failed: the tab opens again (in the
/// background), so its prompt and attachments are not left where nothing shows them. A draft
/// whose workspace is gone is forgotten instead (`false`).
fn recover_closed_draft(state: &mut State, key: &ComposerDraftKey, creation: &Creation) -> bool {
    if !creation.tab_closed {
        return true;
    }
    let Some(id) = key.draft_tab_id() else {
        return true;
    };
    if state
        .workspaces
        .iter()
        .any(|workspace| workspace.id == key.workspace_id)
        || (key.workspace_id.is_empty() && state.standalone_form())
    {
        let layout = state
            .workspace_tabs
            .entry(key.workspace_id.clone())
            .or_default();
        let tab = WorkspaceTabSlot::Other(state.compose.draft_tab(key, id));
        if !layout.panes().any(|(p, _)| p.slots.contains(&tab)) {
            layout.focused_mut().slots.push(tab);
        }
        true
    } else {
        state.clear_composer_draft(key);
        state.compose.forget_draft(key);
        false
    }
}

pub(crate) fn can_withdraw(state: &State) -> bool {
    state.selected_composer_key().is_some_and(|key| {
        !key.is_draft()
            && !key.is_remote()
            && state.compose.pending_sends.values().any(|send| {
                send.agent_id == key.agent_id
                    && !send.accepted
                    && send.dispatch.state.load(Ordering::Relaxed) == SendDispatch::PENDING
            })
    })
}

/// Let the bridge finish any current upload and report withdrawals in lane order.
pub(crate) fn withdraw_pending_sends(state: &State, agent_id: &str) {
    for pending in state.compose.pending_sends.values() {
        if pending.agent_id == agent_id && !pending.accepted {
            pending.dispatch.withdraw();
        }
    }
}

/// The host queued a send meant for now: its queue row, which can still be withdrawn, stands
/// for it instead of a pending one.
pub(crate) fn message_queued(state: &mut State, send_id: u64) {
    if let Some(pending) = state.compose.pending_sends.get_mut(&send_id) {
        pending.queued = true;
    }
}

/// The bridge finished composer send `send_id` (including a withdrawal). An accepted
/// message keeps only its pending row, until the timeline shows the message; a failed one,
/// whose error the bridge reports on its own, goes back into its composer.
pub(crate) fn message_send_finished(state: &mut State, send_id: u64, accepted: bool) {
    if crate::review::feedback_finished(state, send_id, accepted) {
        return;
    }
    if accepted {
        let mut sent = None;
        let mut switched = None;
        if let Some(pending) = state.compose.pending_sends.get_mut(&send_id) {
            pending.accepted = true;
            switched = pending
                .switch
                .is_some()
                .then(|| (pending.key.clone(), pending.queued));
            sent = Some((
                pending.key.workspace_id.clone(),
                pending.attachments.clone(),
            ));
            if pending.queue_subscription_interrupted {
                let agent_id = pending.agent_id.clone();
                let sent_id = pending.sent_id.clone();
                state.reconcile_returned_enqueue(agent_id, &sent_id);
            }
        }
        if let Some((key, queued)) = switched {
            provider_switch::delivered(state, &key, queued);
        }
        if let Some((workspace_id, attachments)) = sent {
            crate::review::sent(state, &workspace_id, &attachments);
        }
        forget_recorded_sends(state);
        state.prune_unfocused_additions();
    } else {
        let workspace_id = state
            .compose
            .pending_sends
            .get(&send_id)
            .map(|pending| pending.key.workspace_id.clone());
        restore_pending_send(state, send_id);
        if let Some(workspace_id) = workspace_id {
            crate::review::send_settled(state, &workspace_id);
        }
    }
}

/// Whether agent `agent_id`'s timeline has the prompt sent under `message_id`.
fn is_recorded(state: &State, agent_id: &str, message_id: &str) -> bool {
    state
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.agents.iter())
        .find(|agent| agent.id == agent_id)
        .is_some_and(|agent| {
            agent.timeline.iter().any(|entry| {
                entry.kind == TimelineKind::User && entry.sent_id() == Some(message_id)
            })
        })
}

/// Forgets admitted queue requests and direct sends the timeline now shows (upstream
/// `observeMessageSubmissionCanonical`).
pub(crate) fn forget_recorded_sends(state: &mut State) {
    let recorded: Vec<u64> = state
        .compose
        .pending_sends
        .iter()
        .filter(|(_, pending)| {
            // A subscription update can precede (or outlive) the send RPC reply.
            if pending.queued {
                pending.accepted
                    || state
                        .queues
                        .get(&pending.agent_id)
                        .is_some_and(|q| q.contains(&pending.sent_id))
            } else {
                pending.accepted && is_recorded(state, &pending.agent_id, &pending.sent_id)
            }
        })
        .map(|(send_id, _)| *send_id)
        .collect();
    for send_id in recorded {
        if let Some(pending) = state.compose.pending_sends.remove(&send_id) {
            // The queue may show the message before its send is answered.
            if !pending.accepted {
                let workspace_id = &pending.key.workspace_id;
                crate::review::sent(state, workspace_id, &pending.attachments);
                if pending.switch.is_some() {
                    provider_switch::delivered(state, &pending.key, pending.queued);
                }
            }
            state
                .compose
                .record_attachments(pending.sent_id, pending.attachments);
        }
    }
}

/// The sends to `agent_id` its timeline does not show yet, oldest first.
pub(crate) fn pending_rows<'a>(state: &'a State, agent_id: &str) -> Vec<PendingRow<'a>> {
    state
        .compose
        .pending_sends
        .values()
        .filter(|pending| {
            !pending.queued
                && pending.agent_id == agent_id
                && !is_recorded(state, agent_id, &pending.sent_id)
        })
        .map(|pending| PendingRow {
            id: &pending.sent_id,
            text: &pending.text,
            attachments: &pending.attachments,
        })
        .collect()
}

/// A message image's cache identity: the daemon that owns the file and its path.
pub(crate) type MessageImageKey = (Option<String>, String);

pub(crate) fn message_image_key(server_id: Option<&str>, path: &str) -> MessageImageKey {
    (server_id.map(str::to_owned), path.to_owned())
}

pub(crate) enum Lightbox {
    Fetching {
        server_id: Option<String>,
        path: String,
    },
    Decoding(Image),
    Ready(Image),
    Zoomed(Image, crate::view::zoom_geometry::Transform),
}

impl Lightbox {
    pub(crate) fn transform(&self) -> crate::view::zoom_geometry::Transform {
        match self {
            Self::Zoomed(_, transform) => *transform,
            _ => crate::view::zoom_geometry::FIT,
        }
    }

    pub(crate) fn set_transform(&mut self, transform: crate::view::zoom_geometry::Transform) {
        if let Self::Ready(image) | Self::Zoomed(image, _) = self {
            *self = if transform == crate::view::zoom_geometry::FIT {
                Self::Ready(image.clone())
            } else {
                Self::Zoomed(image.clone(), transform)
            };
        }
    }
}

pub(crate) fn close_lightbox(state: &mut State) {
    state.compose.lightbox = None;
}

pub(crate) fn open_message_image(state: &mut State, server_id: Option<&str>, path: String) {
    state.compose.lightbox = Some(Lightbox::Fetching {
        server_id: server_id.map(str::to_owned),
        path: path.clone(),
    });
    request_message_image(state, server_id, path);
}

pub(crate) fn open_image(state: &mut State, source: &ImageSource) {
    let cache = &state.compose.image_cache;
    let image = match source {
        ImageSource::Path(path) => cache.file(path, 960.0, 2.0),
        ImageSource::Bytes(bytes) | ImageSource::File { bytes, .. } => cache.load(bytes.clone()),
    };
    state.compose.lightbox = Some(Lightbox::Decoding(image));
    poll_lightbox(&mut state.compose);
}

pub(crate) fn poll_lightbox(store: &mut ComposerStore) -> bool {
    if let Some(Lightbox::Decoding(image)) = &store.lightbox
        && image.is_ready()
    {
        store.lightbox = Some(Lightbox::Ready(image.clone()));
        return true;
    }
    false
}

fn request_message_image(state: &mut State, server_id: Option<&str>, path: String) {
    let key = message_image_key(server_id, &path);
    if state.live_mode {
        if !state.compose.fetching_images.insert(key.clone()) {
            return;
        }
        if state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::FetchMessageImage {
                    server_id: key.0.clone(),
                    path: path.clone(),
                })
                .is_ok()
        }) {
            return;
        }
        state.compose.fetching_images.remove(&key);
    }
    cache_message_image(state, server_id, path, None);
}

pub(crate) fn retry_message_images(state: &mut State) {
    for (server_id, path) in std::mem::take(&mut state.compose.retry_images) {
        request_message_image(state, server_id.as_deref(), path);
    }
}

pub(crate) fn finish_message_image(
    state: &mut State,
    server_id: Option<&str>,
    path: String,
    bytes: Option<Vec<u8>>,
) {
    let key = message_image_key(server_id, &path);
    if state.compose.fetching_images.remove(&key) {
        // Only fail_in_flight schedules retries. A completed error (including
        // an oversized file) uses the local fallback permanently.
        cache_message_image(state, server_id, path, bytes);
    }
}

fn cache_message_image(
    state: &mut State,
    server_id: Option<&str>,
    path: String,
    bytes: Option<Vec<u8>>,
) {
    let fallback = bytes.is_none();
    let bytes = bytes.map(Arc::<[u8]>::from);
    let key = message_image_key(server_id, &path);
    // A failed read from a peer must never fall back to the desktop's own filesystem.
    let allow_local =
        server_id.is_none_or(|server| crate::state::displayed_host(state) == Some(server));
    let failed_bytes = Arc::<[u8]>::from(&[][..]);
    if matches!(
        &state.compose.lightbox,
        Some(Lightbox::Fetching { server_id: waiting_server, path: waiting })
            if waiting == &path && waiting_server.as_deref() == server_id
    ) {
        let source = bytes.clone().map(ImageSource::Bytes).unwrap_or_else(|| {
            if allow_local {
                ImageSource::Path(path.clone().into())
            } else {
                ImageSource::Bytes(failed_bytes.clone())
            }
        });
        open_image(state, &source);
    }
    // A cached failure (or a fallback still decoding) is replaced by a successful read, such as
    // the lightbox's fetch.
    if state
        .compose
        .message_thumbnails
        .get(&key)
        .is_some_and(|thumbnail| !thumbnail.replaceable_by_read())
    {
        return;
    }
    let cache = &state.compose.image_cache;
    let image = match bytes {
        Some(bytes) => cache.load_scaled(bytes, THUMBNAIL_POINTS, THUMBNAIL_SCALE),
        None if allow_local => {
            cache.file_scaled(Path::new(&path), THUMBNAIL_POINTS, THUMBNAIL_SCALE)
        }
        None => cache.load_scaled(failed_bytes, THUMBNAIL_POINTS, THUMBNAIL_SCALE),
    };
    state.compose.message_thumbnails.insert(
        key,
        Thumbnail {
            pixels: image.pixels().clone(),
            failure_reported: false,
            fallback,
            failed_at: fallback.then(Instant::now),
            image: Some(image),
        },
    );
}

pub(crate) fn load_message_thumbnails(
    state: &mut State,
    server_id: Option<&str>,
    entries: &[crate::state::TimelineEntry],
) {
    load_message_thumbnails_at(state, server_id, entries, Instant::now());
}

fn load_message_thumbnails_at(
    state: &mut State,
    server_id: Option<&str>,
    entries: &[crate::state::TimelineEntry],
    now: Instant,
) {
    for image in entries
        .iter()
        .filter(|entry| entry.kind == TimelineKind::User)
        .flat_map(|entry| entry.images.iter())
    {
        let key = message_image_key(server_id, &image.path);
        if image.path.is_empty()
            || !message_thumbnail_needs_fetch(&state.compose.message_thumbnails, &key, now)
        {
            continue;
        }
        request_message_image(state, server_id, image.path.clone());
    }
    // Past a few dozen, the thumbnails no timeline shows any more (one reset, or an agent
    // gone) are dropped.
    if state.compose.message_thumbnails.len() > MAX_MESSAGE_THUMBNAILS {
        let local = crate::state::displayed_host(state).map(str::to_owned);
        let mut shown: HashSet<MessageImageKey> = state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .flat_map(|agent| agent.timeline.iter())
            .flat_map(|entry| entry.images.iter())
            .map(|image| message_image_key(local.as_deref(), &image.path))
            .chain(
                entries
                    .iter()
                    .flat_map(|entry| entry.images.iter())
                    .map(|image| message_image_key(server_id, &image.path)),
            )
            .chain(
                state
                    .compose
                    .attachments
                    .values()
                    .flatten()
                    .filter_map(ComposerAttachment::restored_image_path)
                    .map(|path| message_image_key(local.as_deref(), path)),
            )
            .collect();
        if let Some(view) = &state.remote_agent {
            shown.extend(
                view.session
                    .timeline
                    .iter()
                    .flat_map(|entry| entry.images.iter())
                    .map(|image| message_image_key(Some(&view.server_id), &image.path)),
            );
        }
        state
            .compose
            .message_thumbnails
            .retain(|key, _| shown.contains(key));
        state.compose.retry_images.retain(|key| shown.contains(key));
    }
}

/// Puts a sent message's text and attachments back into its composer (see [`put_back`]).
fn restore_pending_send(state: &mut State, send_id: u64) {
    let Some(pending) = state.compose.pending_sends.remove(&send_id) else {
        return;
    };
    if pending.queued
        && let Some(queue) = state.queues.get_mut(&pending.agent_id)
    {
        queue.rollback_enqueue(&pending.sent_id);
    }
    // A send the timeline already shows reached the agent, whatever its answer said (upstream
    // `rejectMessageSubmission` keeps a provider-acknowledged submission accepted): it is
    // never put back, so it is never sent twice.
    if pending.accepted || is_recorded(state, &pending.agent_id, &pending.sent_id) {
        if pending.switch.is_some() {
            provider_switch::delivered(state, &pending.key, pending.queued);
        }
        state.compose.drop_thumbnails(&pending.attachments);
        return;
    }
    if pending.switch.is_some() {
        state.compose.sent_switches.remove(&pending.key);
    }
    let attachment_ids = pending
        .attachments
        .iter()
        .map(|attachment| attachment.id)
        .collect();
    let put = put_back(
        state,
        &pending.key,
        pending.text.clone(),
        pending.attachments,
        pending.dispatch.withdrawn(),
    );
    // A withdrawal never consumed the retry, even if this was already a resend.
    if put == PutBack::Alone && (!pending.reused_id || pending.dispatch.withdrawn()) {
        state.compose.resends.insert(
            pending.key,
            Resend {
                text: pending.text,
                attachment_ids,
                switch: pending.switch,
                message_id: pending.sent_id,
            },
        );
    }
}

/// Restore in lane order. Only withdrawals may precede newer user input.
/// Track the restored prefix separately so the next withdrawal joins before that input.
pub(crate) fn put_back(
    state: &mut State,
    key: &ComposerDraftKey,
    text: String,
    attachments: Vec<ComposerAttachment>,
    withdrawn: bool,
) -> PutBack {
    let current = state.composer_text(key);
    let current_ids: Vec<_> = state
        .compose
        .attachments
        .get(key)
        .into_iter()
        .flatten()
        .map(|attachment| attachment.id)
        .collect();
    let previous = state.compose.restored.get(key).filter(|restored| {
        if withdrawn {
            current.starts_with(&restored.text) && current_ids.starts_with(&restored.attachment_ids)
        } else {
            current == restored.text && current_ids == restored.attachment_ids
        }
    });
    let put = if state.composer_is_empty(key) {
        PutBack::Alone
    } else if withdrawn || previous.is_some() {
        PutBack::Joined
    } else {
        state.compose.drop_thumbnails(&attachments);
        return PutBack::Dropped;
    };
    let (earlier, mut newer) = current.split_at(previous.map_or(0, |r| r.text.len()));
    if !earlier.is_empty() {
        newer = newer.strip_prefix("\n\n").unwrap_or(newer);
    }
    let join = |a: &str, b: &str| match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}\n\n{b}"),
    };
    let text = join(earlier, &text);
    let merged = join(&text, newer);
    let index = previous.map_or(0, |r| r.attachment_ids.len());
    state.compose.resends.remove(key);
    state.set_composer_text(key, merged);
    let list = state.compose.attachments.entry(key.clone()).or_default();
    let newer = list.split_off(index);
    let mut seen: HashSet<_> = list.iter().map(|attachment| attachment.id).collect();
    list.extend(
        attachments
            .into_iter()
            .filter(|attachment| seen.insert(attachment.id)),
    );
    let attachment_ids = list.iter().map(|attachment| attachment.id).collect();
    list.extend(
        newer
            .into_iter()
            .filter(|attachment| seen.insert(attachment.id)),
    );
    if list.is_empty() {
        state.compose.attachments.remove(key);
    }
    state.compose.restored.insert(
        key.clone(),
        Restored {
            text,
            attachment_ids,
        },
    );
    put
}

/// Base64 (standard alphabet, padded) for `images[].data`.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(ALPHABET[((triple >> 18) & 63) as usize]));
        out.push(char::from(ALPHABET[((triple >> 12) & 63) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((triple >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(triple & 63) as usize])
        } else {
            '='
        });
    }
    out
}

/// A mock Claude agent's config: Opus 5.5 in Auto mode at `thinking`, 12% of its context
/// window used.
pub(crate) fn mock_agent_config(thinking: &str, fast: bool, ultracode: bool) -> AgentConfig {
    let model = "claude-opus-5-5";
    AgentConfig {
        provider: PROVIDER_CLAUDE.to_owned(),
        options: BTreeMap::from([
            ("fast_mode".to_owned(), fast.into()),
            ("ultracode".to_owned(), ultracode.into()),
        ]),
        model: Some(model.to_owned()),
        runtime_model: Some(model.to_owned()),
        thinking_option_id: Some(thinking.to_owned()),
        runtime_thinking_option_id: None,
        mode_id: Some("auto".to_owned()),
        modes: mock_modes(),
        toggles: mock_controls(Some(model))
            .into_iter()
            .map(|mut toggle| {
                toggle.value = match toggle.key.as_str() {
                    "fast_mode" => fast,
                    "ultracode" => ultracode,
                    _ => false,
                };
                toggle
            })
            .collect(),
        usage: Some(ContextUsage {
            used_tokens: 121_400,
            max_tokens: 1_000_000,
        }),
        session: Box::new(SessionReport {
            cost_micros: Some(3_420_000),
            ..SessionReport::default()
        }),
        ..AgentConfig::default()
    }
}

/// Seeds an unanswered live send so integration tests can observe its draft being restored.
#[cfg(debug_assertions)]
pub(crate) fn seed_pending_send_for_test(
    state: &mut State,
    workspace_id: &str,
    agent_id: &str,
    text: &str,
) {
    let key = ComposerDraftKey::new(workspace_id, agent_id);
    let send_id = state.compose.next_send_id();
    state.compose.pending_sends.insert(
        send_id,
        PendingSend {
            key,
            agent_id: agent_id.to_owned(),
            dispatch: SendDispatch::default(),
            sent_id: format!("msg_test_{send_id}"),
            text: text.to_owned(),
            switch: None,
            attachments: Vec::new(),
            reused_id: false,
            queued: false,
            queue_subscription_interrupted: false,
            accepted: false,
        },
    );
}

#[cfg(test)]
#[path = "composer_tests.rs"]
mod tests;
