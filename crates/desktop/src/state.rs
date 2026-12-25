//! Deterministic mock UI state for the native desktop MVP.
//!
//! These types deliberately describe only what the Rune UI owns. They are not daemon
//! wire types, Boa/plugin runtime objects, process state, or a claim that any action
//! has left the process. The `outgoing_actions` and `plugin_events` vectors are the
//! explicit mock boundary that later daemon integration can replace.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};

use paseo_plugin_ui::{
    CommandCenterItemContribution, ComposerPillContribution, NeutralUiTree, PluginIcon,
    PluginUiDiagnostic,
};
use rune::{PointerPress, TextEdit};

use crate::bridge::{
    BridgeCommand, BridgeEvent, PluginGalleryUpdate, RemoteAgentLiveEvent, RemoteAgentPage,
    ViewedAgents,
};
pub use crate::command_center::{ArchiveMetadata, CommandCenter};
use crate::composer::{self, AgentConfig, ComposerStore, ConfigChange};
use crate::i18n::{Lang, tr, trf};
use crate::plugin_sidebar_view::SidebarViewMount;
use crate::preferences::{AppSettings, HOST_LABELS_KEY, PreferenceStore, ThemeSetting};
use crate::sidebar_model::{
    CheckSummary, DiffStat, PrState, ProjectInfo, PullRequestHint, StatusBucket, UsageGlyph,
    UsageReportView, UsageWindowView,
};
use crate::timeline;

mod browser_events;
mod browser_host;
mod browser_routing;
mod connected_hosts;
pub(crate) mod host_access;
mod host_devices;
mod host_directories;
mod host_profile;
pub(crate) mod host_remote_data;
pub(crate) use connected_hosts::*;
#[doc(hidden)]
pub use host_access::{AccessChange, AccessSnapshot};
pub(crate) use host_devices::HostDevices;
pub use host_devices::{DevicePart, HostReach};
pub use host_directories::HostWorkspaceDirectory;
pub(crate) use host_profile::ProfileForm;
#[doc(hidden)]
pub use host_profile::{ProfileField, ProfileSaved};
mod authentication;
#[path = "file_tab.rs"]
pub(crate) mod file_tab;
mod fork;
pub(crate) use authentication::{Account, AuthNotice, AuthPending, active_attempt};
#[doc(hidden)]
pub use authentication::{AuthAsk, AuthCommand, AuthEvent, AuthFailure, AuthReply};
mod mcp_server;
pub(crate) use mcp_server::{McpMenu, McpServers, McpSheet};
#[doc(hidden)]
pub use mcp_server::{McpServerAnswer, McpServerAsk, McpServerPart};
mod navigation;
mod panes;
pub use panes::*;
mod rewind;
mod setup;
pub(crate) mod turn_overlay;
mod workspace_layout;
#[cfg(test)]
pub(crate) use fork::fork_turn;
pub(crate) use fork::{FORK_FAILED, ForkTarget, PendingFork, fork_turn_for};
use paseo_protocol::{
    AgentMetric, AgentPermissionAction, AgentPermissionResponse, AgentTimelineCursor,
    PermissionRequestKind,
};
pub use setup::SetupState;
pub(crate) use setup::open_setup_tab;

/// Daemon connectivity as the shell should present it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected { endpoint: String },
    Connecting { endpoint: String },
    Disconnected { reason: String },
}

impl ConnectionStatus {
    pub fn label(&self, lang: Lang) -> String {
        match self {
            Self::Connected { endpoint } => trf(lang, "接続済み · {0}", &[endpoint]),
            Self::Connecting { endpoint } => trf(lang, "接続中 · {0}", &[endpoint]),
            Self::Disconnected { reason } => trf(lang, "切断 · {0}", &[reason]),
        }
    }
}

/// High-level agent session activity shown by navigation and session controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentStatus {
    #[default]
    Idle,
    Streaming,
    WaitingForPermission,
    Error,
}

impl AgentStatus {
    pub(crate) fn can_interrupt(self) -> bool {
        matches!(self, Self::Streaming | Self::WaitingForPermission)
    }

    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Idle => tr(lang, "アイドル"),
            Self::Streaming => tr(lang, "ストリーミング中"),
            Self::WaitingForPermission => tr(lang, "権限が必要"),
            Self::Error => tr(lang, "エラー"),
        }
    }
}

pub use crate::timeline::{
    NoticeLevel, TextPart, TimelineEntry, TimelineKind, TimelinePosition, ToolCallView, ToolKind,
    ToolStatus,
};

/// A mock agent session in a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentSession {
    /// A synthesized tab name is not an agent title for peer-message attribution.
    pub title_is_placeholder: bool,
    pub provider_session_id: Option<String>,
    pub id: String,
    pub title: String,
    pub provider: String,
    pub status: AgentStatus,
    pub timeline: Vec<TimelineEntry>,
    pub supports_rewind_conversation: bool,
    pub supports_rewind_files: bool,
    pub supports_rewind_both: bool,
    pub pending_permissions: PendingPermissions,
    /// Upstream `requiresAttention`: an unread finish, error or permission notification.
    pub requires_attention: bool,
    /// Upstream `attentionReason` (`finished`, `error` or `permission`).
    pub attention_reason: Option<String>,
    /// Its running background work plus the agents whose finish it awaits (`waitingOn`).
    pub waiting_on: u64,
    /// Upstream `turn.phase === "open"`: a turn is in progress (`activeTurn`). The sidebar
    /// counts only these as running; a lifecycle `running` without an open turn is idle there
    /// (upstream `workspaceAgentStatus`).
    pub turn_open: bool,
    /// When the turn in progress began (Unix milliseconds): its prompt may not be loaded yet.
    pub turn_started_ms: Option<i64>,
    /// When the agent last changed (`attentionTimestamp ?? updatedAt`, ISO-8601).
    pub activity_at: String,
    /// A background agent, which does not drive its workspace's sidebar status.
    pub background: bool,
    /// True for non-roots under upstream's workspace-root-policy. They do not drive
    /// the workspace row's status. Defaults to false.
    pub subagent: bool,
    pub parent_agent_id: Option<String>,
    pub background_count: usize,
    /// Background work that is alive without running. Active heartbeats are always among it.
    pub idle_work: u64,
    /// The model, effort, permission mode and toggles the composer's controls show.
    pub config: AgentConfig,
}

impl AgentSession {
    /// Whether the timeline shows a turn still running: an open turn, or one streaming or
    /// waiting on a permission (upstream's agent stays running then).
    pub(crate) fn turn_running(&self) -> bool {
        self.turn_open
            || matches!(
                self.status,
                AgentStatus::Streaming | AgentStatus::WaitingForPermission
            )
    }
}

/// What kind of checkout a workspace is (upstream `workspaceKind`); a failed row shows its
/// glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceKind {
    #[default]
    Directory,
    LocalCheckout,
    Worktree,
}

pub use paseo_protocol::checkout::CheckoutPrMergeMethod as PrMethod;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitPr {
    pub read_only: bool,
    pub enabled: bool,
    pub url: Option<String>,
    /// Ready methods in menu order, before checkout-specific checks.
    pub methods: Vec<PrMethod>,
    pub preferred: Option<PrMethod>,
    pub requires_sync: bool,
}

/// The git facts the header's git actions read from the descriptor and checkout status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitSummary {
    pub pr: GitPr,
    pub is_dirty: bool,
    /// Commits the upstream branch does not have (`aheadOfOrigin`); none without an upstream.
    pub ahead: Option<u64>,
    /// Commits of the upstream branch this checkout lacks (`behindOfOrigin`).
    pub behind: Option<u64>,
    /// Commits ahead of the base branch (`aheadBehind.ahead`).
    pub ahead_of_base: u64,
    pub behind_of_base: u64,
    /// Exact ref from checkout status, with the legacy display ref as fallback.
    pub base_ref: Option<String>,
    /// The revision the host compares the checkout with (`comparisonBaseRef`); null when the
    /// checkout has none, missing until its status is known.
    pub comparison_base_ref: paseo_protocol::OptionalNullable<String>,
    pub on_base: bool,
    pub can_merge_locally: bool,
    /// The checkout has an origin remote (`remoteUrl`).
    pub has_remote: bool,
    pub remote_url: Option<String>,
    /// The checkout's root on its host, once its status is known.
    pub repo_root: Option<String>,
    /// The workspace's directory relative to that root (`worktreeRelativeCwd`): null outside
    /// it, missing from older daemons.
    pub worktree_relative_cwd: paseo_protocol::OptionalNullable<String>,
    pub is_paseo_owned_worktree: bool,
    /// `upstreamState` from the checkout status; `None` until a status is known (the policy then
    /// infers it from the descriptor like upstream's compatibility path).
    pub upstream_state: Option<GitUpstreamState>,
    /// Whether `pullRemote`/`pushRemote` are non-null; `None` when the status omits either field
    /// (or no status is known), so the policy falls back to `has_remote`.
    pub sync_remotes: Option<GitSyncRemotes>,
    /// The checkout status's `firstPushRemote` is non-null.
    pub has_first_push_remote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitUpstreamState {
    Tracked,
    None,
    Gone,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitSyncRemotes {
    pub pull: bool,
    pub push: bool,
}

/// A workspace and its agent sessions, with the descriptor data the sidebar shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspace {
    /// The host that owns the workspace; empty means the displayed host.
    pub server_id: String,
    pub id: String,
    /// The descriptor's `name` (usually derived from the branch or directory).
    pub name: String,
    /// The project the workspace belongs to (`projectDisplayName`, or its custom name), shown
    /// muted beside the workspace name in the header and as the sidebar's project block.
    pub project_name: String,
    pub project_id: String,
    pub project_root_path: String,
    /// The host project kind, independent of this particular checkout.
    pub git_project: bool,
    pub forge: Option<String>,
    pub forge_web: Option<paseo_protocol::ForgeWeb>,
    pub path: String,
    /// The descriptor's `title` (an agent-written summary); the sidebar prefers it to `name`.
    pub title: Option<String>,
    /// The checkout's current branch (`gitRuntime.currentBranch`; a detached `HEAD` is none).
    pub branch: Option<String>,
    pub kind: WorkspaceKind,
    /// When the workspace was pinned (`pinnedAt`); pinned workspaces lead the sidebar.
    pub pinned_at: Option<String>,
    /// Names from the descriptor, resolved against the host's separate label catalog.
    pub labels: Vec<String>,
    pub archiving_at: Option<String>,
    /// The daemon's own status bucket (`status`).
    pub server_status: StatusBucket,
    /// How much the workspace's agents are waiting on (`waitingOn`).
    pub waiting_on: u64,
    /// The active heartbeats of the workspace's agents (`heartbeatCount`).
    pub heartbeat_count: u64,
    pub status_entered_at: Option<String>,
    /// Only a missing field allows estimating the last prompt from loaded timelines.
    pub last_user_message_at: paseo_protocol::OptionalNullable<String>,
    pub created_at: Option<String>,
    pub activity_at: Option<String>,
    pub diff_stat: Option<DiffStat>,
    pub pull_request: Option<PullRequestHint>,
    pub git: Option<GitSummary>,
    /// Background workspaces are hidden from the sidebar, as upstream's default view hides them.
    pub background: bool,
    pub agents: Vec<AgentSession>,
}

impl Workspace {
    pub(crate) fn supports_worktrees(&self) -> bool {
        self.git_project || self.git.is_some() || self.kind != WorkspaceKind::Directory
    }

    /// The row title: the descriptor's title, else its name (upstream `workspaceTitleSource:
    /// "title"`).
    pub fn display_title(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(&self.name)
    }
}

/// A plugin route belongs to the current daemon connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginScreenRoute {
    pub plugin_id: String,
    pub screen_id: String,
    /// The pre-0.11 `addSidebarItem` row that opened the screen (upstream's `/sidebar/<id>`
    /// route): its title and icon head the page.
    pub sidebar_item: Option<String>,
    pub params: BTreeMap<String, String>,
}

/// Settings replaces the entire shell. Other pages share the sidebar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Workspace,
    /// 履歴: the agent history list beside the sidebar (upstream's `/sessions` route).
    History,
    Schedules,
    PluginScreen(PluginScreenRoute),
    Settings,
}

/// The Settings page's sections. Upstream groups them as このデバイス (client settings) and ホスト
/// (the connected daemon's settings); only sections with working content are listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsSection {
    /// 一般: the app language.
    #[default]
    General,
    /// 外観: the theme.
    Appearance,
    Sidebar,
    Chat,
    Shortcuts,
    Notifications,
    About,
    Providers,
    AgentProfiles,
    Tools,
    Projects,
    Workspaces,
    Usage,
    Terminals,
    /// デーモン: the connection to the daemon.
    Devices,
    McpServer,
    Daemon,
    /// プラグイン: installed plugins, their switches, reloads, runtime state and logs.
    Plugins,
}

impl SettingsSection {
    pub(crate) fn uses_daemon_config(self) -> bool {
        matches!(
            self,
            Self::Daemon
                | Self::Devices
                | Self::AgentProfiles
                | Self::Tools
                | Self::Workspaces
                | Self::Terminals
        )
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Appearance => "appearance",
            Self::Sidebar => "sidebar",
            Self::Chat => "chat",
            Self::Shortcuts => "shortcuts",
            Self::Notifications => "notifications",
            Self::About => "about",
            Self::Providers => "providers",
            Self::AgentProfiles => "agent-profiles",
            Self::Tools => "tools",
            Self::Projects => "projects",
            Self::Workspaces => "workspaces",
            Self::Terminals => "terminals",
            Self::Usage => "usage",
            Self::Devices => "devices",
            Self::McpServer => "mcp-server",
            Self::Daemon => "daemon",
            Self::Plugins => "plugins",
        }
    }
}

/// Which palette the shell draws with. Upstream follows the system appearance by default
/// (`auto`), and its appearance settings can pin light, dark or a plugin's theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
    /// One of `theme_variants::VARIANTS`, all of them dark.
    Variant(ThemeSetting),
    /// The palette is the one in the settings.
    Plugin {
        dark: bool,
    },
}

impl ThemePreference {
    /// Whether the dark palette applies, given the system appearance.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark | Self::Variant(_) => true,
            Self::Plugin { dark } => dark,
        }
    }
}

/// A tab of the selected workspace other than one of its agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTab {
    ArchivedAgent {
        agent_id: String,
    },
    WorkingDiff,
    PullRequest,
    File {
        path: String,
    },
    /// The workspace's setup commands and their live output.
    Setup,
    /// A draft "new agent" tab. Its composer will create the agent; until then it shows the
    /// empty new-agent state.
    NewAgent {
        id: u32,
    },
    /// The new-workspace form owns a draft while its destination does not yet exist.
    NewWorkspace {
        id: u32,
    },
    Browser {
        browser_id: String,
    },
    /// A workspace terminal on the displayed host (upstream `kind: "terminal"`).
    Terminal {
        terminal_id: String,
    },
    /// A child the provider runs inside one of the workspace's agents, read-only.
    ProviderSubagent {
        parent: String,
        id: String,
    },
    /// A plugin panel scoped to the workspace or one of its agents.
    PluginPanel {
        plugin_id: String,
        panel_id: String,
        agent_id: Option<String>,
    },
}

impl WorkspaceTab {
    /// The stable element key of the tab's chip.
    pub fn key(&self) -> String {
        match self {
            Self::ArchivedAgent { agent_id } => format!("tab-archived-{agent_id}"),
            Self::Browser { browser_id } => format!("tab-browser-{browser_id}"),
            Self::Terminal { terminal_id } => format!("tab-terminal-{terminal_id}"),
            Self::ProviderSubagent { parent, id } => format!("tab-subagent-{parent}:{id}"),
            Self::WorkingDiff => "tab-working-diff".into(),
            Self::PullRequest => "tab-pull-request".into(),
            Self::Setup => "tab-setup".into(),
            Self::File { path } => format!("tab-file-{path}"),
            Self::NewAgent { id } => format!("tab-new-agent-{id}"),
            Self::NewWorkspace { id } => format!("tab-new-workspace-{id}"),
            Self::PluginPanel {
                plugin_id,
                panel_id,
                agent_id,
            } => match agent_id {
                Some(agent) => format!("tab-plugin-{plugin_id}:{panel_id}:agent:{agent}"),
                None => format!("tab-plugin-{plugin_id}-{panel_id}"),
            },
        }
    }
}

/// One position in the workspace's tab strip. A create response can precede the first
/// directory snapshot containing its agent, even by several unrelated directory updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTabSlot {
    Agent(String),
    PendingAgent(String),
    Other(WorkspaceTab),
}

impl WorkspaceTabSlot {
    pub(crate) fn agent_id(&self) -> Option<&str> {
        match self {
            Self::Agent(id) | Self::PendingAgent(id) => Some(id),
            Self::Other(_) => None,
        }
    }

    fn listed_agent(&self) -> Option<&str> {
        match self {
            Self::Agent(id) => Some(id),
            _ => None,
        }
    }
}

/// The selected workspace's active tab: its selected agent, or one of its other tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ActiveTab {
    #[default]
    Agent,
    Other(WorkspaceTab),
}

/// The shell's dropdown menus; at most one is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellMenu {
    WorkspaceProject,
    WorkspaceRef,
    SidebarDisplay,
    /// The header's "…" workspace menu.
    Workspace,
    Scripts,
    /// The tab bar's "+" new-tab menu.
    NewTab,
    /// The header's open-in-editor chevron menu.
    Editor,
    /// The header's git actions chevron menu.
    Git,
    GitBase,
    GitBranch,
    /// The footer's usage details popover.
    Usage,
    Hosts,
    /// The footer's ヘルプとサポート menu.
    Help,
    /// The plugin icons that do not fit on the footer's icon line.
    FooterMore,
    /// The composer's "+" attachment menu.
    ComposerAttach,
    ComposerResources,
    /// The composer's model selector.
    ComposerModel,
    /// The composer's effort selector.
    ComposerThinking,
    /// The composer's permission mode selector.
    ComposerMode,
    /// The composer's folded provider toggles (機能), on a narrow toolbar.
    ComposerFeatures,
    /// The active agent's child sessions.
    Subagents,
    /// The children of the provider subagent that a pane shows.
    NestedSubagents(Option<u64>),
    /// The active agent's running background tasks.
    BackgroundWork,
    /// The active agent's task list.
    Tasks,
    /// The schedules that prompt the active agent.
    Heartbeats,
    /// A plugin pill's menu or popover ([`crate::plugin_composer::OpenPill`]).
    PluginPill,
    /// The plugin buttons that do not fit in the header.
    PluginHeader,
    /// The list of a plugin's control ([`crate::plugin_composer::OpenControl`]).
    PluginControl,
}

/// Stages of the header branch switcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchStep {
    Suggestions,
    Switch,
    Save,
    Retry,
    Restore(u32),
    Pop,
}

#[derive(Clone, Debug)]
pub(crate) struct BranchSwitch {
    pub workspace_id: String,
    pub cwd: String,
    pub source: String,
    pub target: String,
    pub prompt: Option<BranchStep>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitAction {
    Branch(BranchStep),
    CreatePr,
    ViewPr,
    MergePr(PrMethod),
    Commit,
    Pull,
    Push,
    /// `checkout_pull_request`, then `checkout_push_request` once the pull succeeded.
    PullAndPush,
    SetBase,
    UpdateFromBase,
    MergeLocally,
    Refresh,
}

/// Fully specified operation, captured before handing control to the bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitRequest {
    Branches(crate::bridge::BranchReply<Vec<String>>),
    SwitchBranch { branch: String, retry: bool },
    StashSave(String),
    StashPop(u32),
    CreatePr,
    MergePr(PrMethod),
    Commit,
    Pull,
    Push,
    PullAndPush,
    SetBase(String),
    UpdateFromBase(String),
    MergeLocally(String),
    Refresh,
}

impl GitRequest {
    pub fn action(&self) -> GitAction {
        match self {
            Self::Branches(_) => GitAction::Branch(BranchStep::Suggestions),
            Self::SwitchBranch { retry, .. } => GitAction::Branch(if *retry {
                BranchStep::Retry
            } else {
                BranchStep::Switch
            }),
            Self::StashSave(_) => GitAction::Branch(BranchStep::Save),
            Self::StashPop(_) => GitAction::Branch(BranchStep::Pop),
            Self::CreatePr => GitAction::CreatePr,
            Self::MergePr(method) => GitAction::MergePr(*method),
            Self::Commit => GitAction::Commit,
            Self::Pull => GitAction::Pull,
            Self::Push => GitAction::Push,
            Self::PullAndPush => GitAction::PullAndPush,
            Self::UpdateFromBase(_) => GitAction::UpdateFromBase,
            Self::MergeLocally(_) => GitAction::MergeLocally,
            Self::SetBase(_) => GitAction::SetBase,
            Self::Refresh => GitAction::Refresh,
        }
    }
}

impl GitAction {
    pub fn key(self) -> &'static str {
        match self {
            Self::Branch(_) => "switch-branch",
            Self::CreatePr => "create-pr",
            Self::ViewPr => "view-pr",
            Self::MergePr(PrMethod::Squash) => "merge-pr-squash",
            Self::MergePr(PrMethod::Merge) => "merge-pr-merge",
            Self::MergePr(PrMethod::Rebase) => "merge-pr-rebase",
            Self::Commit => "commit",
            Self::Pull => "pull",
            Self::Push => "push",
            Self::PullAndPush => "pull-and-push",
            Self::UpdateFromBase => "update-from-base",
            Self::MergeLocally => "merge-locally",
            Self::SetBase => "set-base",
            Self::Refresh => "refresh",
        }
    }

    /// Upstream ja `workspace.git.actions.*.label`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Branch(_) => "ブランチを切り替え",
            Self::CreatePr => "PRを作成",
            Self::ViewPr => "PRを表示",
            Self::MergePr(PrMethod::Squash) => "PRをマージ（スカッシュ）",
            Self::MergePr(PrMethod::Merge) => "PRをマージ（マージ）",
            Self::MergePr(PrMethod::Rebase) => "PRをマージ（リベース）",
            Self::Commit => "コミット",
            Self::Pull => "プル",
            Self::Push => "プッシュ",
            Self::PullAndPush => "プルしてプッシュ",
            Self::UpdateFromBase => "ベースから更新",
            Self::MergeLocally => "ローカルでマージ",
            Self::SetBase | Self::Refresh => "更新",
        }
    }

    pub fn pending_label(self) -> &'static str {
        match self {
            Self::Branch(_) => "更新中...",
            Self::CreatePr => "PRを作成中...",
            Self::ViewPr => "PRを表示",
            Self::MergePr(_) => "PRをマージ中...",
            Self::Commit => "コミット中...",
            Self::Pull => "プル中...",
            Self::Push => "プッシュ中...",
            Self::PullAndPush => "プルしてプッシュ中...",
            Self::UpdateFromBase => "更新中...",
            Self::MergeLocally => "マージ中...",
            Self::SetBase | Self::Refresh => "更新中...",
        }
    }

    pub fn success_label(self) -> &'static str {
        match self {
            Self::Branch(_) => "更新しました",
            Self::CreatePr => "PRが作成されました",
            Self::ViewPr => "PRを表示",
            Self::MergePr(_) => "PRがマージされました",
            Self::Commit => "コミットしました",
            Self::Pull => "プルしました",
            Self::Push => "プッシュしました",
            Self::PullAndPush => "プルしてプッシュしました",
            Self::UpdateFromBase => "更新しました",
            Self::MergeLocally => "マージしました",
            Self::SetBase | Self::Refresh => "更新しました",
        }
    }

    pub fn failure_title(self) -> &'static str {
        match self {
            Self::Branch(BranchStep::Save) => "変更のスタッシュに失敗しました",
            Self::Branch(_) => "ブランチの切り替えに失敗しました",
            Self::CreatePr => "PRの作成に失敗しました",
            Self::ViewPr => "PRを表示",
            Self::MergePr(_) => "PRのマージに失敗しました",
            Self::Commit => "コミットに失敗しました",
            Self::Pull => "プルに失敗しました",
            Self::Push => "プッシュに失敗しました",
            Self::PullAndPush => "プルしてプッシュに失敗しました",
            Self::UpdateFromBase => "ベースからの更新に失敗しました",
            Self::MergeLocally => "マージに失敗しました",
            Self::SetBase | Self::Refresh => "更新に失敗しました",
        }
    }
}

/// Progress of the latest git action on one workspace. A failure returns to idle (the entry is
/// removed) and shows only as the visible error, as upstream's store does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitActionStatus {
    Pending,
    Succeeded,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GitActionState {
    pub action: GitAction,
    pub status: GitActionStatus,
    /// When a success caption goes back to the plain label (the frame clock, seconds); set by
    /// the first poll that sees the success.
    pub shown_until: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerInfoView {
    pub desktop_managed: bool,
    pub server_id: String,
    pub hostname: Option<String>,
    pub version: Option<String>,
    /// What the daemon runs on (`machineKind`), such as `laptop`.
    pub machine_kind: Option<String>,
    pub features: BTreeSet<String>,
    /// The account this app is signed in to (`currentAccount`).
    pub current_account: Option<paseo_protocol::UserMessageAuthor>,
}

/// Which session a handshake came from: the managing daemon, or a routed host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerInfoRole {
    /// The managing daemon's own session.
    Manager,
    /// A routed session connected to the host with this id.
    Routed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProviderView {
    pub id: String,
    pub label: String,
    pub status: String,
    pub enabled: Option<bool>,
    pub error: Option<String>,
    pub model_count: usize,
    pub source: Option<String>,
    pub models: Vec<(String, String)>,
    pub description: Option<String>,
    /// The account the provider signs in with.
    pub authentication: Option<paseo_protocol::AuthenticationLink>,
}

#[derive(Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum DaemonAction {
    Idle,
    Restarting(String),
    Restarted,
    Updating(paseo_protocol::DaemonUpdatePhase),
    AwaitingUpdateRestart(String),
    Updated(String),
    Error(String),
}

impl DaemonAction {
    pub(crate) fn busy(&self) -> bool {
        matches!(
            self,
            Self::Restarting(_) | Self::Updating(_) | Self::AwaitingUpdateRestart(_)
        )
    }
}

/// An editor or file manager the header can open the workspace in (upstream editor targets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorTarget {
    pub icon_path: Option<std::path::PathBuf>,
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub(crate) enum PeerLookup {
    Pending,
    Failed,
    Resolved(Option<Box<HistoryEntry>>),
}

/// One row of the 履歴 list: an agent, archived or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Placement and archive time for grouping command-center search hits.
    pub archive: Option<ArchiveMetadata>,
    pub has_workspace_placement: bool,
    pub agent_id: String,
    pub workspace_id: Option<String>,
    pub title: String,
    pub provider: String,
    /// Upstream ja `agentList.status.*`.
    pub status_label: String,
    pub archived: bool,
    /// Where the agent ran.
    pub cwd: String,
    /// Original updatedAt, including its time zone.
    pub updated: String,
}

/// Loading state of the 履歴 list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HistoryState {
    #[default]
    NotLoaded,
    Loading,
    Loaded(Vec<HistoryEntry>),
    Failed(String),
}

pub(crate) type HistoryReply<T> = std::sync::mpsc::Receiver<Result<T, String>>;

#[derive(Default)]
pub(crate) struct WorkspaceRecovery {
    pub rows: Vec<paseo_protocol::ArchivedWorkspacePayload>,
    pub list: Option<HistoryReply<Vec<paseo_protocol::ArchivedWorkspacePayload>>>,
    pub restoring: Option<(String, HistoryReply<()>)>,
    pub awaiting_directory: Option<String>,
}

#[derive(Default)]
pub(crate) struct ArchivedTab {
    pub session: AgentSession,
    /// The workspace of the agent.
    pub workspace_id: Option<String>,
    // Only success advances this cursor, so a retry repeats the failed read.
    pub start_cursor: Option<AgentTimelineCursor>,
    pub has_older: bool,
    pub error: Option<String>,
}

/// A pending rewind requested from the remote view, cleared by its reply.
pub(crate) struct RemotePendingRewind {
    pub(crate) request_id: u64,
    pub(crate) mode: paseo_protocol::AgentRewindMode,
    pub(crate) text: String,
}

/// An agent conversation opened from a peer link on another host. It is kept apart from the
/// local workspace tabs, history list and timeline caches.
pub(crate) struct RemoteAgentView {
    pub server_id: String,
    pub agent_id: String,
    /// The workspace that owns the agent on its host (upstream `context.workspaceId`).
    pub workspace_id: Option<String>,
    pub host_label: String,
    pub request_id: u64,
    pub loading: bool,
    pub pending_before: Option<AgentTimelineCursor>,
    pub error: Option<String>,
    pub session: AgentSession,
    pub start_cursor: Option<AgentTimelineCursor>,
    pub has_older: bool,
    /// Older history beyond the latest page is part of `session.timeline`, so a periodic
    /// tail re-read must not replace it.
    pub loaded_older: bool,
    /// Manual history reads pin older rows against the live row cap (#588).
    pub retention: timeline::Retention,
    /// The wire epoch of the shown timeline; a page read in another epoch replaces it.
    pub epoch: Option<String>,
    /// Rewinds observed in `epoch`, keyed like `TimelinePage`'s `retirements`.
    pub retirements: BTreeMap<(String, u64), u64>,
    /// The oldest prompt of the active rewind segment, when the host reports it.
    pub active_segment_start_seq: Option<u64>,
    /// Whether the bridge's live subscription to this remote agent is established.
    pub live: bool,
    /// Pending permission requests reported by the live stream or page read.
    pub pending_permissions: PendingPermissions,
    /// The host advertises the `rewind` feature (upstream `hostSupportsFeature`).
    pub supports_rewind: bool,
    /// The host delivers rewinds on the live timeline (`timelineRewindOperations`).
    pub rewind_applies_live: bool,
    /// A rewind sent to the host whose reply is still awaited.
    pub pending_rewind: Option<RemotePendingRewind>,
    pub sending: bool,
    pub send_request_id: u64,
    pub send_error: Option<String>,
    /// The provider whose model controls were last requested for this remote agent.
    pub(crate) controls_provider: Option<String>,
    /// The model the controls request was last sent for.
    pub(crate) controls_model: Option<Option<String>>,
    /// The model `session.config.toggles` belong to, once listed.
    pub(crate) controls_loaded: Option<Option<String>>,
}

/// A failed remote send: retrying the same content reuses its message id so the daemon
/// answers from its receipt instead of delivering the prompt twice (#525).
struct RemoteResend {
    text: String,
    attachments: Vec<u64>,
    switch: Option<Box<paseo_protocol::QueuedProviderSwitch>>,
    message_id: String,
}

/// A remote send whose reply is still awaited, with the trimmed text that was sent (#544).
struct RemoteSend {
    request_id: u64,
    message_id: String,
    text: String,
    /// The composer text before trimming, compared against edits made while the send is in
    /// flight (#580).
    raw_text: String,
    attachments: Vec<u64>,
    /// Whether it moves the agent to another provider.
    switches: bool,
    /// A queued send clears the composer and shows an optimistic queue row until it fails.
    queued: bool,
    queued_attachments: Vec<composer::ComposerAttachment>,
}

#[derive(Default)]
pub(crate) struct HistoryControls {
    pub archived_tabs: BTreeMap<String, ArchivedTab>,
    pub archived_reads: BTreeMap<String, HistoryReply<crate::bridge::ArchivedTimelinePage>>,
    pub recovery: WorkspaceRecovery,
    pub search_supported: bool,
    pub scene_now_ms: Option<i64>,
    pub query: TextEdit,
    pub due: Option<std::time::Instant>,
    pub request: Option<String>,
    pub next: Option<String>,
    pub offset_minutes: i64,
    pub archived_workspace: Option<String>,
    pub archived_request: Option<String>,
    pub archived: HistoryState,
    pub reopening: Option<HistoryOpen>,
}

pub(crate) enum HistoryPhase {
    Restoring {
        workspace_id: String,
        acknowledged: bool,
    },
    Refreshing,
    AwaitingUpsert(String),
    Refreshed,
}

pub(crate) struct HistoryOpen {
    pub phase: HistoryPhase,
    /// Set when what the user looks at shows the agent anyway.
    pub stay: bool,
    pub has_workspace_placement: bool,
    pub request_id: String,
    pub agent_id: String,

    pub deadline: std::time::Instant,
}

/// A workspace row's context menu, opened by a secondary press (at its point) or its "…".
#[derive(Clone, Debug, PartialEq)]
pub struct RowMenu {
    pub workspace_id: String,
    pub point: Option<PointerPress>,
}

/// Identity within a plugin, shared by the tab strip, explorer and runtime worker.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginPanelTarget {
    pub panel_id: String,
    pub agent_id: Option<String>,
}

impl From<&str> for PluginPanelTarget {
    fn from(panel_id: &str) -> Self {
        Self {
            panel_id: panel_id.into(),
            agent_id: None,
        }
    }
}

/// (Plugin, target, location) for each mounted panel in the selected workspace.
pub type OpenPluginPanels = BTreeSet<(String, PluginPanelTarget, String)>;

/// A plugin workspace panel the "+" menu can open as a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginPanelEntry {
    pub icon: Option<PluginIcon>,
    pub plugin_id: String,
    pub panel_id: String,
    pub agent_id: Option<String>,
    pub title: String,
}

/// The mock local-plugin counter panel shown outside live mode.
pub(crate) const MOCK_COUNTER_PLUGIN_ID: &str = "local-example";
pub(crate) const MOCK_COUNTER_PANEL_ID: &str = "counter";
pub(crate) const MOCK_COUNTER_PANEL_TITLE: &str = "Plugin counter";

pub(crate) type PermissionKey = (String, String);
/// A remote permission request on a host, kept apart from local keys and widget state.
pub(crate) type RemotePermissionKey = (String, String, String);

/// Which permission request a card edits and answers: a local agent's or the remote view's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PermissionTarget {
    Local(PermissionKey),
    Remote {
        server_id: String,
        agent_id: String,
        permission_id: String,
    },
}

#[derive(Default)]
pub(crate) struct PermissionDraft {
    pub collapsed: bool,
    pub page: usize,
    pub answers: BTreeMap<usize, QuestionAnswer>,
    pub submitted: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub(crate) struct QuestionAnswer {
    pub selected: Vec<usize>,
    pub other: TextEdit,
}

/// A summary-only request for callers without protocol data.
#[derive(Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: String,
}

impl From<PermissionRequest> for PendingPermission {
    fn from(r: PermissionRequest) -> Self {
        Self {
            id: r.id,
            workspace_id: r.workspace_id,
            agent_id: r.agent_id,
            tool_name: r.tool_name,
            summary: r.summary,
            detail: r.detail,
            kind: PermissionRequestKind::Tool,
            actions: vec![],
            input: BTreeMap::new(),
            plan: None,
            preview: None,
        }
    }
}

/// Preserve daemon order and a single card per request across snapshots and live updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingPermissions(Vec<PendingPermission>);

impl PendingPermissions {
    pub fn push(&mut self, request: impl Into<PendingPermission>) {
        let request = request.into();
        if let Some(old) = self.0.iter_mut().find(|old| old.id == request.id) {
            *old = request;
        } else {
            self.0.push(request);
        }
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut PendingPermission> {
        self.0.iter_mut()
    }
}
impl std::ops::Deref for PendingPermissions {
    type Target = [PendingPermission];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl FromIterator<PendingPermission> for PendingPermissions {
    fn from_iter<I: IntoIterator<Item = PendingPermission>>(iter: I) -> Self {
        let mut requests = Self::default();
        for request in iter {
            requests.push(request);
        }
        requests
    }
}

#[derive(Clone, PartialEq)]
pub struct PendingPermission {
    pub kind: PermissionRequestKind,
    pub actions: Vec<AgentPermissionAction>,
    pub input: BTreeMap<String, serde_json::Value>,
    pub plan: Option<String>,
    pub preview: Option<ToolCallView>,
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: String,
}

// Protocol actions contain only strings and enums, all with total equality.
impl Eq for PendingPermission {}

impl std::fmt::Debug for PendingPermission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingPermission")
            .field("id", &self.id)
            .field("workspace_id", &self.workspace_id)
            .field("agent_id", &self.agent_id)
            .field("tool_name", &self.tool_name)
            .field("summary", &"<redacted>")
            .field("detail", &"<redacted>")
            .finish()
    }
}

impl PendingPermission {
    pub(crate) fn belongs_to(&self, workspace_id: &str, agent_id: &str) -> bool {
        self.workspace_id == workspace_id && self.agent_id == agent_id
    }
}

pub(crate) const MAX_PLUGIN_LOG_ENTRIES: usize = 100;

/// Daemon-reported lifecycle status for one installed plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginStatus {
    Running,
    Disabled,
    Failed,
}

impl PluginStatus {
    pub fn label(self, lang: Lang) -> &'static str {
        let key = match self {
            Self::Running => "稼働中",
            Self::Disabled => "無効化済み",
            Self::Failed => "失敗 (状態)",
        };
        let translated = tr(lang, key);
        translated.strip_suffix(" (状態)").unwrap_or(translated)
    }
}

/// One queued client-plugin execution consent prompt (upstream
/// `PluginExecutionApprovalRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginApprovalRequest {
    /// Monotonic ID so an answer for an older prompt can never answer a newer one.
    pub id: u64,
    pub server_id: String,
    pub plugin_id: String,
}

/// Per-input editing state for a live plugin settings screen.
#[derive(Clone, Debug)]
pub(crate) struct PluginInputTarget {
    pub plugin_id: String,
    pub panel_id: String,
    pub revision: u64,
    pub handler_id: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct PluginTextInputState {
    pub edit: TextEdit,
    /// The last value supplied by the plugin tree, used to detect external resets without
    /// overwriting in-progress typing.
    pub plugin_value: String,
    pub pending_edit: bool,
    /// The latest `onChangeText` handler rendered for this field.
    pub target: Option<PluginInputTarget>,
    /// The event sent to the plugin worker and waiting for a newer rendered tree.
    pub in_flight: Option<PluginInputTarget>,
}

/// Catalog/settings metadata for one installed plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInstallation {
    pub id: String,
    pub registry_id: Option<String>,
    pub title: String,
    pub version: String,
    pub source: String,
    pub enabled: bool,
    /// The daemon stops when this plugin fails.
    pub required: bool,
    pub status: PluginStatus,
    pub directory: String,
    pub error: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub media: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PluginTab {
    #[default]
    Installed,
    Discover,
}

/// UI projection of a registry listing, including its daemon install source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PluginRegistryEntry {
    pub id: String,
    pub title: String,
    pub description: String,
    pub source: String,
    pub author: Option<String>,
    pub author_github: Option<String>,
    pub author_npm: Option<String>,
    pub author_bio: Option<String>,
    pub author_website: Option<String>,
    pub icon: Option<String>,
    pub media: Vec<String>,
    pub installs: Option<u64>,
    pub version: Option<String>,
    pub repository_url: Option<String>,
    pub license: Option<String>,
    pub requirements_paseo: Option<String>,
    pub requirements_app: Option<String>,
    pub categories: Vec<String>,
    pub artifact_kind: String,
    /// The package of an npm listing.
    pub npm_package: Option<String>,
    pub artifact_commit: Option<String>,
    pub review_policy_url: Option<String>,
    pub scorecard_health_grade: Option<String>,
    pub review_status: Option<String>,
    pub review_score: Option<u8>,
    pub review_note_count: Option<u64>,
    /// The listing's place among the registry's featured plugins.
    pub featured_rank: Option<usize>,
    pub published_at: Option<String>,
    pub updated_at: Option<String>,
    /// The listing's `translations`, keyed by locale tag.
    pub translations: BTreeMap<String, PluginListingTranslation>,
    pub links: Vec<PluginActionLink>,
    pub funding: Vec<PluginFundingLink>,
}

/// A link the author put on the listing (upstream `PluginActionLinkSchema`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
pub struct PluginActionLink {
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub icon: Option<String>,
}

/// A way to support the author (upstream `PluginFundingLinkSchema`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
pub struct PluginFundingLink {
    pub url: String,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

/// One locale of a registry listing's `translations` (upstream `PluginListingTranslationSchema`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
pub struct PluginListingTranslation {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub media: Option<Vec<String>>,
}

/// How many listings the directory shows before "show more" (upstream `LISTING_PAGE`).
pub(crate) const LISTING_PAGE: usize = 50;

/// What the plugin directory shows, and its open menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginBrowse {
    /// `None` is every category.
    pub(crate) category: Option<String>,
    pub(crate) sort: PluginSort,
    pub(crate) limit: usize,
    pub(crate) menu: Option<PluginBrowseMenu>,
}

impl Default for PluginBrowse {
    fn default() -> Self {
        Self {
            category: None,
            sort: PluginSort::default(),
            limit: LISTING_PAGE,
            menu: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PluginBrowseMenu {
    Category,
    Sort,
    /// The links of the open plugin's page.
    Links,
}

/// Upstream `DirectorySort`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PluginSort {
    #[default]
    Popular,
    Recent,
    Name,
}

/// The registry locale tag for the app language, as used for listing translations.
pub fn registry_locale(lang: Lang) -> &'static str {
    match lang {
        Lang::Ja => "ja",
        Lang::En => "en",
    }
}

/// Upstream `pluginMediaKind`: a registry media URL is a video when its path ends in `.mp4` or
/// `.webm`, and an image otherwise.
pub fn plugin_media_is_video(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let path = rest.find('/').map_or("", |index| &rest[index..]);
    let extension = path.rsplit('.').next().unwrap_or_default();
    extension.eq_ignore_ascii_case("mp4") || extension.eq_ignore_ascii_case("webm")
}

impl PluginRegistryEntry {
    /// Upstream `resolveTranslationField`: exact tag, then base tag; English locales never
    /// resolve a translation.
    fn translation_field<'a, T: ?Sized>(
        &'a self,
        locale: &str,
        pick: impl Fn(&'a PluginListingTranslation) -> Option<&'a T>,
    ) -> Option<&'a T> {
        let base = locale.split('-').next().unwrap_or(locale);
        if base.eq_ignore_ascii_case("en") {
            return None;
        }
        if let Some(value) = self.translations.get(locale).and_then(&pick) {
            return Some(value);
        }
        if base != locale {
            return self.translations.get(base).and_then(&pick);
        }
        None
    }

    /// Upstream `pluginLocalizedText(..).name`.
    pub fn localized_title(&self, locale: &str) -> &str {
        self.translation_field(locale, |entry| entry.name.as_deref())
            .unwrap_or(&self.title)
    }

    /// Upstream `pluginLocalizedText(..).description`.
    pub fn localized_description(&self, locale: &str) -> &str {
        self.translation_field(locale, |entry| entry.description.as_deref())
            .unwrap_or(&self.description)
    }

    /// Upstream `pluginLocalizedMedia`: localized media unless missing or empty.
    pub fn localized_media(&self, locale: &str) -> &[String] {
        self.translation_field(locale, |entry| entry.media.as_deref())
            .filter(|media| !media.is_empty())
            .unwrap_or(&self.media)
    }

    /// Upstream `listingImages`: image media for `locale`, falling back to the default images
    /// when the localized media is video-only.
    pub fn images(&self, locale: &str) -> Vec<String> {
        let media = self.localized_media(locale);
        let images: Vec<String> = media
            .iter()
            .filter(|url| !plugin_media_is_video(url))
            .cloned()
            .collect();
        if !images.is_empty() || std::ptr::eq(media, self.media.as_slice()) {
            return images;
        }
        self.media
            .iter()
            .filter(|url| !plugin_media_is_video(url))
            .cloned()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PluginPageTab {
    #[default]
    Settings,
    Overview,
    Scorecard,
    Updates,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRegistryDetail {
    #[serde(default)]
    pub readme: String,
    #[serde(default)]
    pub overview_translations: BTreeMap<String, String>,
    #[serde(default)]
    pub health: Option<PluginHealthDetail>,
    #[serde(default)]
    pub review: Option<PluginReviewDetail>,
    #[serde(default)]
    pub history: Vec<PluginRevisionDetail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHealthDetail {
    #[serde(default)]
    pub grade: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub signals: Vec<PluginHealthSignalDetail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHealthSignalDetail {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub summary: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginReviewDetail {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub score: u8,
    #[serde(default)]
    pub reviewed_at: Option<String>,
    #[serde(default)]
    pub review_url: Option<String>,
    #[serde(default)]
    pub policy_url: Option<String>,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub notes: Vec<PluginReviewItemDetail>,
    #[serde(default)]
    pub passed: Vec<PluginReviewItemDetail>,
    #[serde(default)]
    pub capabilities: Vec<PluginReviewItemDetail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginReviewItemDetail {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub details: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRevisionDetail {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub review_url: Option<String>,
}

/// A plugin mutation explicitly requested by the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginActionKind {
    Enable,
    Disable,
    Reload,
    Require,
    Unrequire,
}

impl PluginActionKind {
    fn not_sent_title(self, lang: Lang) -> &'static str {
        match self {
            Self::Enable => tr(lang, "プラグインの有効化要求を送信できませんでした"),
            Self::Disable => tr(lang, "プラグインの無効化要求を送信できませんでした"),
            Self::Reload => tr(lang, "プラグインの再読み込み要求を送信できませんでした"),
            Self::Require | Self::Unrequire => {
                tr(lang, "プラグインの設定変更要求を送信できませんでした")
            }
        }
    }
}

/// The bridge's terminal result for one plugin mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginActionOutcome {
    Succeeded,
    Failed {
        code: Option<String>,
        message: String,
    },
}

/// Per-plugin mutation progress shown in settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginActionStatus {
    InFlight,
    Succeeded,
    Failed {
        code: Option<String>,
        message: String,
    },
}

/// The latest mutation requested for one plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginActionState {
    pub action: PluginActionKind,
    pub status: PluginActionStatus,
}

impl PluginActionState {
    pub fn in_flight(&self) -> bool {
        matches!(&self.status, PluginActionStatus::InFlight)
    }
}

/// One stdout/stderr row in the bounded plugin log tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginLogStream {
    Stdout,
    Stderr,
}

impl PluginLogStream {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// UI-ready plugin log data; it is owned text rather than a daemon wire object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLogEntry {
    pub sequence: u64,
    pub timestamp: String,
    pub stream: PluginLogStream,
    pub message: String,
}

/// Progress for an explicit plugin-log read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginLogRequestState {
    Loading,
    Failed {
        code: Option<String>,
        message: String,
    },
}

/// UI-ready state for one plugin-contributed workspace panel. The tree is owned data already
/// rendered by the plugin runtime worker; it is never a Boa object or callback.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginWorkspacePanelSnapshot {
    pub locations: Vec<String>,
    pub location: String,
    pub icon: Option<PluginIcon>,
    pub plugin_id: String,
    pub panel_id: String,
    pub agent_id: Option<String>,
    /// Workspace whose render input produced `tree`/`error`. The UI shows and dispatches only
    /// panels whose workspace matches the current selection.
    pub workspace_id: String,
    /// The registered title, or what the panel calls its tab while it is mounted.
    pub title: String,
    /// The panel has unsaved changes: its tab shows a dot and asks before it closes.
    pub modified: bool,
    /// How narrow the Explorer may get while it shows the panel.
    pub min_width: Option<u32>,
    pub tree: Option<NeutralUiTree>,
    pub error: Option<String>,
}

impl PluginWorkspacePanelSnapshot {
    pub(crate) fn tab_title(&self) -> String {
        let mark = if self.modified { "● " } else { "" };
        format!("{mark}{}", self.title)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginRowKey {
    pub server: String,
    pub agent: String,
    pub plugin: String,
    pub item: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRowInput {
    pub compact: bool,
    pub item: std::sync::Arc<crate::timeline::PluginItem>,
    pub timestamp_ms: i64,
    pub theme: crate::theme::PluginTheme,
    pub host_label: String,
}

pub type PluginRows = std::collections::BTreeMap<PluginRowKey, PluginRowInput>;

#[derive(Clone, Debug, PartialEq)]
pub struct PluginRowSnapshot {
    pub input: PluginRowInput,
    pub tree: Option<std::sync::Arc<NeutralUiTree>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginConsoleEntry {
    pub stream: paseo_plugin_ui::ConsoleStream,
    pub message: String,
}

/// Per-plugin runtime details retained across client reloads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginRuntimeDetails {
    pub console: std::collections::VecDeque<PluginConsoleEntry>,
    pub cleanup_error: Option<String>,
}

/// One workspace row badge item, with what it draws on each workspace of its host.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginRowBadgeSnapshot {
    pub item: paseo_plugin_ui::PluginWorkspaceRowBadgeItem,
    /// By workspace; an item that draws nothing there has no entry.
    pub trees: std::collections::BTreeMap<String, std::sync::Arc<paseo_plugin_ui::NeutralUiTree>>,
}

/// Latest owned projection for one live plugin client runtime.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginRuntimeSnapshot {
    pub plugin_id: String,
    pub error: Option<String>,
    pub last_shutdown_cleanup_invoked: bool,
    pub timeline_transformers: Vec<paseo_plugin_ui::TimelineTransformerContribution>,
    pub timeline_renderers: Vec<paseo_plugin_ui::TimelineRendererRegistration>,
    /// None until the plugin's client has started, or cannot. See [`Self::started`].
    pub themes: Option<Vec<paseo_plugin_ui::PluginThemeContribution>>,
    pub timeline: std::collections::BTreeMap<PluginRowKey, PluginRowSnapshot>,
    pub panels: Vec<PluginWorkspacePanelSnapshot>,
    /// The pre-0.11 `addSidebarItem` rows, which the sidebar draws itself.
    pub sidebar_items: Vec<paseo_plugin_ui::PluginLegacySidebarItem>,
    pub row_badges: Vec<PluginRowBadgeSnapshot>,
    pub diagnostics: Vec<PluginUiDiagnostic>,
    pub command_center_items: Vec<CommandCenterItemContribution>,
    pub shortcuts: crate::plugin_shortcuts::PluginShortcuts,
    pub attachment_sources: Vec<paseo_plugin_ui::AttachmentSourceContribution>,
    pub composer_pills: Vec<ComposerPillContribution>,
    pub composer: crate::plugin_composer::ComposerSnapshot,
    pub file_panels: crate::file_panels::FilePanelsSnapshot,
}

impl PluginRuntimeSnapshot {
    /// Whether the plugin's client has started, or cannot: nothing more will come of waiting.
    pub(crate) fn started(&self) -> bool {
        self.themes.is_some()
    }
}

/// State backing the local-plugin counter workspace panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCounterState {
    pub value: u32,
    pub handled_by: Option<String>,
}

/// A user-visible recoverable error banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleError {
    pub title: String,
    pub message: String,
}

/// A host that does not let this client in, and what the user types to get in.
pub struct Refusal {
    pub host: crate::bridge::HostRefusal,
    pub(crate) entry: TextEdit,
    /// The user would rather enter the password than an invitation.
    pub(crate) prefers_password: bool,
    pub(crate) error: Option<String>,
    pub(crate) connecting: bool,
}

impl Refusal {
    pub(crate) fn new(host: crate::bridge::HostRefusal) -> Self {
        let mut refusal = Self {
            host,
            entry: TextEdit::default(),
            prefers_password: false,
            error: None,
            connecting: false,
        };
        refusal.clear();
        refusal
    }

    pub(crate) fn wants_password(&self) -> bool {
        self.host.password && (self.prefers_password || !self.host.invite)
    }

    fn clear(&mut self) {
        self.entry = TextEdit::default();
        if self.wants_password() {
            self.entry = std::mem::take(&mut self.entry).secure();
        }
        self.error = None;
    }

    pub(crate) fn switch(&mut self) {
        self.prefers_password = !self.prefers_password;
        self.clear();
    }
}

/// Signs in to the host that refused the connection with what the user typed.
pub(crate) fn submit_sign_in(state: &mut State) {
    let lang = state.settings.lang();
    let Some(refusal) = &mut state.refusal else {
        return;
    };
    if refusal.connecting {
        return;
    }
    let text = &refusal.entry.text;
    let entered = if refusal.wants_password() {
        (!text.is_empty())
            .then(|| paseo_client::Entered::Password(text.clone()))
            .ok_or("続行するにはパスワードを入力してください。")
    } else {
        paseo_client::invite_of_link(text)
            .map(paseo_client::Entered::Invite)
            .ok_or("無効な招待リンク")
    };
    match entered {
        Err(error) => refusal.error = Some(tr(lang, error).to_owned()),
        Ok(entered) => {
            refusal.error = None;
            refusal.connecting = state
                .bridge_commands
                .as_ref()
                .is_some_and(|commands| commands.send(BridgeCommand::SignIn(entered)).is_ok());
        }
    }
}

/// Actions the user asked the UI to perform. These are records of intent in mock
/// state, not delivery receipts from a daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockOutgoingAction {
    PromptSubmitted {
        workspace_id: String,
        agent_id: String,
        prompt: String,
    },
    InterruptRequested {
        workspace_id: String,
        agent_id: String,
    },
    PermissionResponded {
        permission_id: String,
        approved: bool,
    },
    PluginEnabledSet {
        plugin_id: String,
        enabled: bool,
    },
    PluginReloadRequested {
        plugin_id: String,
    },
    PluginCounterIncrementRequested {
        plugin_id: String,
        input_value: u32,
    },
    WorkspacePinSet {
        workspace_id: String,
        pinned: bool,
    },
    WorkspaceCreateRequested {
        project_id: String,
        path: String,
    },
    /// プロジェクトを追加: the live app asks for a folder first.
    AddProjectRequested,
    OpenProjectWindow {
        project_id: String,
        workspace_id: Option<String>,
    },
    GitActionRequested {
        workspace_id: String,
        request: GitRequest,
    },
    OpenInEditorRequested {
        editor_id: String,
        path: String,
        /// The file whose tab is shown and the line it was opened at.
        file: Option<(String, Option<u64>)>,
    },
    HistoryRequested,
    /// A file path link in a reply, which the live app opens in the preferred editor.
    OpenFileRequested {
        editor_id: Option<String>,
        path: String,
    },
    /// A help menu link (Discord, GitHub issue) the live app opens in the browser.
    ExternalUrlRequested {
        url: String,
    },
    /// A composer control change (model, effort, mode or a toggle) of an existing agent.
    AgentConfigChanged {
        agent_id: String,
        change: ConfigChange,
    },
    /// The composer's "+" menu asked for the native file picker.
    AttachmentPickerRequested {
        images_only: bool,
    },
    /// A draft composer created an agent (`agent.create.request`).
    AgentCreateRequested {
        workspace_id: String,
        prompt: String,
        model: Option<String>,
        mode_id: Option<String>,
        thinking_option_id: Option<String>,
        options: paseo_protocol::ProviderOptions,
    },
}

/// Deterministic plugin panel events. `handled_by` names the mock explicitly so the
/// UI cannot be mistaken for a successful daemon RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginEvent {
    CounterIncremented { value: u32, handled_by: String },
}

/// The key of an agent's queue in [`State::queues`]. Local agents use their id; remote agents use
/// their composer key so an id on another host cannot share a queue with a local agent.
pub(crate) fn queue_key(server_id: Option<&str>, agent_id: &str) -> String {
    match server_id {
        Some(server_id) => format!("remote-composer-{server_id}-{agent_id}"),
        None => agent_id.to_owned(),
    }
}

/// Whether `key` names a queue kept for an agent on another host.
pub(crate) fn is_remote_queue_key(key: &str) -> bool {
    key.starts_with("remote-composer-")
}

/// Whose composer text, attachments and draft config: an agent's, or a draft's (`draft:N` for
/// a "新しいエージェント" tab, `draft:empty` for a workspace without agents).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ComposerDraftKey {
    pub workspace_id: String,
    pub agent_id: String,
    /// Set for an agent shown from another host; its composer never shares state with a
    /// local agent of the same id.
    pub server_id: Option<String>,
    /// Set for the composer of a plugin's `AgentChat`, which edits apart from the agent's tab.
    pub(crate) chat: Option<u64>,
}

impl ComposerDraftKey {
    const DRAFT_PREFIX: &'static str = "draft:";

    pub fn new(workspace_id: &str, agent_id: &str) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            agent_id: agent_id.to_owned(),
            server_id: None,
            chat: None,
        }
    }

    /// The composer of an agent on another host.
    pub fn remote(server_id: &str, agent_id: &str) -> Self {
        Self {
            workspace_id: String::new(),
            agent_id: agent_id.to_owned(),
            server_id: Some(server_id.to_owned()),
            chat: None,
        }
    }

    /// The composer of a draft agent tab.
    pub fn draft_tab(workspace_id: &str, id: u32) -> Self {
        Self::new(workspace_id, &format!("{}{id}", Self::DRAFT_PREFIX))
    }

    /// The composer of a workspace without agents.
    pub fn empty_workspace(workspace_id: &str) -> Self {
        Self::new(workspace_id, &format!("{}empty", Self::DRAFT_PREFIX))
    }

    /// The composer of the agent's own tab, whose settings its chats share.
    pub(crate) fn of_agent(&self) -> Self {
        Self {
            chat: None,
            ..self.clone()
        }
    }

    /// Whether this composer belongs to an agent on another host.
    pub fn is_remote(&self) -> bool {
        self.server_id.is_some()
    }

    /// The key of this composer's agent queue in [`State::queues`].
    pub(crate) fn queue_key(&self) -> String {
        queue_key(self.server_id.as_deref(), &self.agent_id)
    }

    /// Whether sending creates an agent rather than messaging one.
    pub fn is_draft(&self) -> bool {
        self.server_id.is_none() && self.agent_id.starts_with(Self::DRAFT_PREFIX)
    }

    /// The draft tab this composer belongs to.
    pub fn draft_tab_id(&self) -> Option<u32> {
        if self.is_remote() {
            return None;
        }
        self.agent_id
            .strip_prefix(Self::DRAFT_PREFIX)
            .and_then(|id| id.parse().ok())
    }
}

pub(crate) struct AppearanceDrafts {
    pub ui: rune_kit::NumberFieldState,
    pub content: rune_kit::NumberFieldState,
    pub code: rune_kit::NumberFieldState,
    pub family: TextEdit,
    pub syntax_open: bool,
}

impl From<&AppSettings> for AppearanceDrafts {
    fn from(settings: &AppSettings) -> Self {
        let size = |value: f32| rune_kit::NumberFieldState::new(Some(value.into()));
        Self {
            ui: size(settings.ui_base_font_size),
            content: size(settings.content_font_size),
            code: size(settings.code_font_size),
            family: TextEdit::new(settings.mono_font_family.clone()),
            syntax_open: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimelineLoad {
    #[default]
    Idle,
    Loading,
    Failed,
    Retrying,
}

/// Only threshold crossings need to wake the poll hook. Rune reports these after layout,
/// including when a page changes height without a scroll gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimelineViewport {
    pub away: bool,
    pub near_top: bool,
}

impl TimelineViewport {
    pub fn measured(pos: rune::ScrollPos) -> Option<Self> {
        let remaining = pos.max[1] - pos.offset[1];
        (pos.viewport[1] > 0.0).then_some(Self {
            away: remaining > 1.0,
            // A screen ahead, so the page before is there when the reader arrives.
            near_top: pos.max[1] <= 0.5 || (pos.offset[1] <= pos.viewport[1] && remaining > 1.0),
        })
    }
}

/// Whether a recorded rewind retired `entry` in its epoch (`retire_from_seq..seq`).
fn entry_retired(retirements: &BTreeMap<(String, u64), u64>, entry: &TimelineEntry) -> bool {
    entry.position.as_ref().is_some_and(|at| {
        retirements
            .iter()
            .any(|((epoch, seq), from)| at.retired_by(epoch, *seq, *from))
    })
}

/// Whether incoming tail rows continue the rows already shown: the oldest positioned incoming
/// row overlaps or is adjacent to the newest positioned shown row. A tail starting past the
/// shown end leaves a gap that a merge cannot bridge, so it must replace the shown window.
fn remote_tail_continues(rows: &[TimelineEntry], entries: &[TimelineEntry]) -> bool {
    let Some(oldest) = entries.iter().find_map(|entry| entry.position.as_deref()) else {
        return true;
    };
    let Some(newest) = rows
        .iter()
        .rev()
        .find_map(|entry| entry.position.as_deref())
    else {
        return true;
    };
    if oldest.epoch != newest.epoch {
        return false;
    }
    let lowest = oldest
        .covers
        .iter()
        .map(|&(start, end)| start.min(end))
        .min()
        .map_or(oldest.seq, |cover| cover.min(oldest.seq));
    let highest = newest
        .covers
        .iter()
        .map(|&(start, end)| start.max(end))
        .max()
        .map_or(newest.seq_end, |cover| cover.max(newest.seq_end))
        .max(newest.seq);
    lowest <= highest.saturating_add(1)
}

/// Applies a live tail or replacement page to the remote view, keeping loaded older pages on
/// an ordinary tail read and replacing the timeline on an epoch change or reset (#545).
/// Returns true when the page replaced or first established the shown timeline (#578).
fn apply_remote_agent_live_page(view: &mut RemoteAgentView, page: RemoteAgentPage) -> bool {
    let epoch_changed = match (&view.epoch, page.epoch.as_deref()) {
        (Some(previous), Some(epoch)) => previous != epoch,
        _ => false,
    };
    let first_epoch = view.epoch.is_none() && page.epoch.is_some();
    let replaced = epoch_changed || page.reset || first_epoch;
    if epoch_changed {
        view.retirements.clear();
        view.loaded_older = false;
    }
    if replaced {
        view.retention = Default::default();
    }
    if let Some(epoch) = page.epoch.as_deref() {
        view.epoch = Some(epoch.to_owned());
        for cut in &page.retirements {
            view.retirements
                .entry((epoch.to_owned(), cut.seq))
                .or_insert(cut.retire_from_seq);
        }
    }
    if epoch_changed || page.reset {
        view.active_segment_start_seq = page.active_segment_start_seq;
    } else {
        view.active_segment_start_seq = view
            .active_segment_start_seq
            .max(page.active_segment_start_seq);
    }
    let mut entries = page.entries;
    {
        let retirements = &view.retirements;
        entries.retain(|entry| !entry_retired(retirements, entry));
        view.session
            .timeline
            .retain(|entry| !entry_retired(retirements, entry));
    }
    if epoch_changed || page.reset {
        view.session.timeline = entries;
        view.loaded_older = false;
        view.start_cursor = page.start_cursor;
        view.has_older = page.has_older && view.start_cursor.is_some();
    } else if remote_tail_continues(&view.session.timeline, &entries) {
        view.retention
            .merge_history(&mut view.session.timeline, entries, false);
        if !view.loaded_older {
            view.start_cursor = page.start_cursor;
            view.has_older = page.has_older && view.start_cursor.is_some();
        }
    } else {
        // The reconnect tail cannot reach the rows still shown (including loaded older pages),
        // so replace them and let "load older" start from this page (#F1-b).
        view.session.timeline = entries;
        view.loaded_older = false;
        view.start_cursor = page.start_cursor;
        view.has_older = page.has_older && view.start_cursor.is_some();
        view.retention = Default::default();
    }
    view.error = None;
    if let Some(title) = page.title.filter(|title| !title.trim().is_empty()) {
        view.session.title = title;
    }
    if let Some(provider) = page.provider.filter(|provider| !provider.trim().is_empty()) {
        view.session.provider = provider;
    }
    if let Some(status) = page.status {
        view.session.status = status;
    }
    if let Some(config) = page.config {
        view.session.config = *config;
    }
    if let Some(cwd) = page.cwd {
        view.session.config.cwd = cwd;
    }
    if let Some(workspace_id) = page.workspace_id.filter(|id| !id.trim().is_empty()) {
        view.workspace_id = Some(workspace_id);
    }
    if let Some(requires_attention) = page.requires_attention {
        view.session.requires_attention = requires_attention;
        view.session.attention_reason = page.attention_reason;
    }
    if let Some(pending) = page.pending_permissions {
        view.pending_permissions = pending.into_iter().collect();
    }
    apply_remote_page_capabilities(
        view,
        page.supports_rewind,
        page.rewind_applies_live,
        page.supports_rewind_conversation,
        page.supports_rewind_files,
        page.supports_rewind_both,
    );
    replaced
}

fn apply_remote_page_capabilities(
    view: &mut RemoteAgentView,
    supports_rewind: Option<bool>,
    rewind_applies_live: Option<bool>,
    conversation: Option<bool>,
    files: Option<bool>,
    both: Option<bool>,
) {
    if let Some(supports_rewind) = supports_rewind {
        view.supports_rewind = supports_rewind;
    }
    if let Some(rewind_applies_live) = rewind_applies_live {
        view.rewind_applies_live = rewind_applies_live;
    }
    if let Some(conversation) = conversation {
        view.session.supports_rewind_conversation = conversation;
    }
    if let Some(files) = files {
        view.session.supports_rewind_files = files;
    }
    if let Some(both) = both {
        view.session.supports_rewind_both = both;
    }
}

/// Rows a turn is read back to its prompt within, without being scrolled to.
const TURN_FILL_ROWS: usize = 960;

#[derive(Default)]
pub(crate) struct TimelinePage {
    pub(crate) active_segment_start_seq: Option<u64>,
    // A page requested before a rewind can arrive after the live operation.
    retirements: BTreeMap<(String, u64), u64>,
    pub start_cursor: Option<AgentTimelineCursor>,
    pub has_older: bool,
    pub older_request: Option<u64>,
    requested_start: Option<AgentTimelineCursor>,
    pub load: TimelineLoad,
    pub(crate) history_ready: bool,
    /// Whether the agent's tab is scrolled up, and what it shows.
    pub away: bool,
    pub viewport: Rc<Cell<Option<TimelineViewport>>>,
    /// The same of the plugins' chats, which scroll apart from the tab.
    pub away_chats: BTreeSet<u64>,
    pub chat_viewports: Rc<RefCell<BTreeMap<u64, TimelineViewport>>>,
    /// The key of the first message in the viewport, which paging in older rows holds in place.
    pub first_row: Option<String>,
    older_failed: bool,
    pub prompts: Vec<paseo_protocol::AgentTimelinePrompt>,
    pub outline: crate::view::session::outline::Outline,
    prompt_request: Option<u64>,
    /// The rows changed since they were last saved.
    unsaved: bool,
    save_at: Option<std::time::Instant>,
    retained: Vec<navigation::Window>,
    jump: Option<navigation::Jump>,
    retention: timeline::Retention,
}

impl TimelinePage {
    /// `partial` is whether the newest turn still lacks its prompt, `tab` whether the agent's
    /// tab is on the screen, and `chats` holds the chats that are.
    fn poll_viewport(
        &mut self,
        partial: bool,
        tab: bool,
        chats: &crate::agent_chat::AgentChats,
    ) -> (bool, bool) {
        let mut views = self.chat_viewports.borrow_mut();
        views.retain(|id, _| chats.contains(*id));
        let away = views.iter().filter(|(_, view)| view.away);
        let away = away.map(|(id, _)| *id).collect();
        let mut moved = self.away_chats != away;
        self.away_chats = away;
        let tab = self.viewport.get().filter(|_| tab);
        if let Some(view) = tab {
            moved |= self.away != view.away;
            self.away = view.away;
        }
        if tab.is_none() && views.is_empty() {
            return (moved, false);
        }
        let near_top = tab.iter().chain(views.values()).any(|view| view.near_top);
        drop(views);
        let load = (near_top || partial)
            && self.jump.is_none()
            && self.status() == TimelineLoad::Idle
            && self.oldest().is_some()
            && self.older_request.is_none();
        (moved, load)
    }

    /// Whether the agent's tab, or that chat, is scrolled up.
    pub(crate) fn is_away(&self, chat: Option<u64>) -> bool {
        chat.map_or(self.away, |chat| self.away_chats.contains(&chat))
    }

    /// Waits for the next measurement.
    fn forget_viewports(&self) {
        self.viewport.set(None);
        self.chat_viewports.borrow_mut().clear();
    }

    fn retired(&self, entry: &TimelineEntry) -> bool {
        entry_retired(&self.retirements, entry)
    }

    fn trimmed(&mut self, cursor: Option<AgentTimelineCursor>) {
        if let Some(cursor) = cursor {
            self.advance_tail(cursor);
            self.has_older = true;
            self.forget_viewports();
        }
    }

    pub fn finish(
        &mut self,
        request: Option<u64>,
        start: Option<AgentTimelineCursor>,
        has_older: bool,
    ) -> bool {
        if let Some(id) = request {
            if self.older_request != Some(id) {
                return false;
            }
            self.older_request = None;
            if !self.finish_before(start, has_older) {
                return false;
            }
        } else {
            self.history_ready = true;
            self.load = TimelineLoad::Idle;
            // An 'after' response describes the right edge, not the oldest loaded page.
            if self.start_cursor.is_none() {
                self.has_older = has_older && start.is_some();
                self.start_cursor = start;
            }
        }
        // Wait for a measurement of the new layout, even if the old one was underfilled.
        self.forget_viewports();
        true
    }

    pub fn status(&self) -> TimelineLoad {
        if self.load != TimelineLoad::Idle || !self.older_failed {
            self.load
        } else if self.older_request.is_some() {
            TimelineLoad::Retrying
        } else {
            TimelineLoad::Failed
        }
    }

    fn fail_older(&mut self) {
        self.older_failed = true;
    }

    pub fn failed(&mut self, request: Option<u64>) {
        if request.is_none() {
            self.load = TimelineLoad::Failed;
        } else if self.older_request == request {
            self.older_request = None;
            self.fail_older();
        }
    }
}

pub(crate) struct ProjectWindowTarget {
    pub project_id: String,
    pub workspace_id: Option<String>,
}

/// The in-flight host switch the UI optimistically applied, kept so a failure can be reverted.
pub(crate) struct PendingHostSwitch {
    pub(crate) request_id: u64,
    pub(crate) requested: String,
    pub(crate) target: Option<String>,
    pub(crate) previous_active_host: Option<String>,
    pub(crate) previous_selected_workspace: String,
    pub(crate) previous_projects_loaded: bool,
    pub(crate) saved_directory: bool,
}

/// A workspace to select once the host switched to for it delivers its directory, and a reply
/// link file or a terminal to open in that workspace once it is selected.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingHostWorkspace {
    pub(crate) server_id: String,
    pub(crate) workspace_id: String,
    pub(crate) file: Option<PendingHostFile>,
    pub(crate) terminal: Option<String>,
}

/// A file tab target opened on another host after navigating to its workspace (upstream
/// `openInlineFile` + `navigateToWorkspace`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingHostFile {
    pub(crate) path: String,
    pub(crate) resolved_path: Option<String>,
    pub(crate) base: Option<String>,
    pub(crate) lines: Option<(u64, u64)>,
}

/// Complete native UI state for the deterministic desktop MVP.
pub struct State {
    pub(crate) forge_search: bool,
    pub(crate) queue_supported: bool,
    pub(crate) queues: BTreeMap<String, composer::queue::Queue>,
    pub(crate) plugin_icons: Rc<crate::plugin_icons::GlyphCache>,
    pub(crate) tracks: crate::tracks::Tracks,
    /// Where the pointer last was over a plugin's control that tells of hovering, by its path:
    /// in the window and in the control.
    pub(crate) plugin_hover_points: BTreeMap<String, [f32; 4]>,
    /// Where the pointer last moved over what scrolls in a plugin's view, in the window.
    pub(crate) plugin_pointer: Option<[f32; 2]>,
    pub(crate) chats: crate::agent_chat::AgentChats,
    /// Keep closed child tabs out of directory reconciliation until explicitly reopened.
    pub(crate) closed_child_tabs: BTreeSet<String>,
    /// The workspace, a tab and the tab it was opened from (upstream `parentTabIdByTabId`).
    pub(crate) tab_parents: Vec<(String, WorkspaceTabSlot, WorkspaceTabSlot)>,
    /// Agent ID to workspace, pane and pre-close tab index, independent of menu lifetime.
    pub(crate) pending_archives: BTreeMap<String, (String, u64, usize)>,
    /// Ignore stale directory snapshots until the subscription observes removal.
    pub(crate) archived_until_removed: BTreeSet<String>,
    pub(crate) tab_actions: crate::tab_menu::TabActions,
    pub(crate) switcher: Option<crate::workspace_switcher::Session>,
    layout: workspace_layout::Layout,
    pub connection: ConnectionStatus,
    pub workspaces: Vec<Workspace>,
    pub selected_workspace: String,
    pub selected_agent: String,
    pub composer: TextEdit,
    composer_drafts: BTreeMap<ComposerDraftKey, String>,
    /// Editors parked while their owner is not active, keeping caret, selection and undo
    /// history. The text's source of truth stays `composer_drafts` / `remote_drafts` / prefs.
    parked_composers: BTreeMap<ComposerDraftKey, TextEdit>,
    composer_owner: Option<ComposerDraftKey>,
    draft_server: Option<String>,
    draft_deadline: Option<std::time::Instant>,
    pub(crate) recalled_prompt: Option<usize>,
    pub pending_permission: Option<PendingPermission>,
    pub(crate) permission_responses: BTreeSet<PermissionKey>,
    pub(crate) permission_drafts: BTreeMap<PermissionKey, PermissionDraft>,
    /// The pane whose permission requests `selected_permissions` exposes for one render pass.
    /// `None` uses the selected agent.
    permission_render_target: std::cell::RefCell<Option<(String, String)>>,
    pub plugins: Vec<PluginInstallation>,
    pub selected_plugin: String,
    /// Whether the settings plugin gallery shows the selected plugin's detail page.
    pub plugin_page: bool,
    /// The registry listing the page shows while no installed plugin came from it.
    pub(crate) plugin_listing: Option<String>,
    pub plugin_page_tab: PluginPageTab,
    pub plugin_registry_details: BTreeMap<String, Result<PluginRegistryDetail, String>>,
    pub plugin_registry_detail_pending: BTreeSet<String>,
    selected_settings_screen: Option<(String, String)>,
    mounted_settings_screen: Option<(String, String)>,
    pub plugin_tab: PluginTab,
    plugin_tab_chosen: bool,
    pub plugin_search: TextEdit,
    pub plugin_descriptions: BTreeMap<String, String>,
    pub client_plugins: BTreeSet<String>,
    /// Editing buffers and dropdown state owned by rendered plugin settings screens.
    pub(crate) plugin_text_inputs: BTreeMap<String, PluginTextInputState>,
    pub(crate) plugin_select_open: Option<String>,
    pub(crate) plugin_browse: PluginBrowse,
    pub(crate) plugin_ui_revision: Cell<u64>,
    /// Sequential client-plugin execution consent prompts (upstream
    /// `PluginExecutionApprovals` queue).
    pub(crate) plugin_approval_queue: Vec<PluginApprovalRequest>,
    plugin_approval_next_id: u64,
    plugin_approval_completed: usize,
    pub(crate) confirm_plugin_approval_bypass: bool,
    pub plugin_registry: Option<Vec<PluginRegistryEntry>>,
    /// Every category of the registry, in its order.
    pub(crate) plugin_categories: Vec<String>,
    pub plugins_enabled: Option<bool>,
    pub plugin_updates: std::collections::HashMap<String, paseo_protocol::PluginUpdatePreview>,
    pub plugin_update_preview_pending: bool,
    pub plugin_update_preview_error: Option<String>,
    pub plugin_update_pending: bool,
    pub pending_plugin_removal: Option<String>,
    pub plugin_busy: bool,
    pub plugin_error: Option<String>,
    pub plugin_actions: BTreeMap<String, PluginActionState>,
    pub plugin_logs: BTreeMap<String, Vec<PluginLogEntry>>,
    pub plugin_log_states: BTreeMap<String, PluginLogRequestState>,
    pub(crate) explorer_open: bool,
    explorer_on_workspace_page: bool,
    pub(crate) explorers: BTreeMap<String, crate::explorer::Model>,
    pub(crate) explorer_generation: u64,
    pub(crate) quit_guard: crate::tab_menu::QuitGuard,
    pub(crate) quit_confirmation: Option<crate::tab_menu::QuitConfirmation>,
    pub(crate) files: file_tab::Files,
    pub(crate) vim: crate::vim::Memory,
    pub(crate) file_discard: Option<file_tab::Discard>,
    /// The Explorer tab to ask about before it closes with unsaved changes, and its workspace.
    pub(crate) explorer_discard: Option<(String, (String, PluginPanelTarget))>,
    file_events: Option<Receiver<crate::bridge::FileBridgeEvent>>,
    pub(crate) explorer_agent_tabs: BTreeMap<String, BTreeSet<(String, PluginPanelTarget)>>,
    pub(crate) explorer_panels: BTreeMap<String, (String, PluginPanelTarget)>,
    pub(crate) plugin_rows: std::cell::RefCell<Vec<crate::view::session::PluginRow>>,
    pub(crate) timeline_transforms:
        std::cell::RefCell<crate::timeline_transform::TimelineTransforms>,
    /// What the bridge last heard: the sidebar's visibility, the open screen, the hidden items and
    /// the plugin's view in the sidebar.
    pub(crate) plugin_navigation: std::cell::RefCell<(
        bool,
        Option<PluginScreenRoute>,
        crate::preferences::HiddenSidebarItems,
        SidebarViewMount,
    )>,
    /// The connected host has reported its plugins, or failed to.
    pub(crate) plugins_listed: bool,
    plugin_compact: std::cell::Cell<bool>,
    pub(crate) plugin_pills: crate::plugin_composer::PluginPills,
    pub(crate) plugin_controls: crate::plugin_composer::PluginControls,
    pub(crate) file_panels: crate::file_panels::FilePanels,
    pub(crate) plugin_theme: std::cell::Cell<crate::theme::PluginTheme>,
    pub(crate) requested_rows: PluginRows,
    pub plugin_runtime_details: BTreeMap<String, PluginRuntimeDetails>,
    plugin_back_stack: Vec<Page>,
    pub(crate) plugin_surfaces: Vec<PluginWorkspacePanelSnapshot>,
    pub plugin_runtime_snapshots: Vec<PluginRuntimeSnapshot>,
    pub counter: PluginCounterState,
    pub visible_error: Option<VisibleError>,
    pub refusal: Option<Refusal>,
    pub outgoing_actions: Vec<MockOutgoingAction>,
    pub plugin_events: Vec<PluginEvent>,
    /// The page filling the window.
    pub page: Page,
    /// The section the Settings page shows.
    pub settings_section: SettingsSection,
    /// A narrow window shows either the list of sections or one of them, as upstream's compact
    /// settings do.
    pub(crate) settings_list: bool,
    pub(crate) shortcut_capture: Option<crate::shortcuts::Capture>,
    pub(crate) shortcut_pending: Option<crate::shortcuts::Pending>,
    pub(crate) shortcut_mismatch: bool,
    /// How many plugin actions were asked for: names the last one.
    pub(crate) plugin_runs: u64,
    /// The key the last one was asked for with, for when the plugin passes it on.
    pub(crate) plugin_key: Option<crate::shortcuts::PluginKey>,
    /// The palette choice from Settings → 外観 (kept for the session only).
    pub prefs: PreferenceStore,
    pub(crate) provider_cache: PreferenceStore,
    pub(crate) sidebar_layout: crate::sidebar_layout::SidebarLayout,
    /// The open pages of the sidebar's display menu.
    pub(crate) sidebar_menu: crate::sidebar_layout::DisplayMenu,
    pub(crate) sidebar_order: crate::preferences::SidebarOrder,
    pub(crate) sidebar_drop: Option<(crate::sidebar_layout::SidebarDrag, bool)>,
    pub(crate) badge_hold: crate::shortcuts::BadgeHold,
    pub(crate) sidebar_numbers: bool,
    pub(crate) onboarding: Onboarding,
    pub(crate) projects_loaded: bool,
    pub settings: AppSettings,
    pub(crate) bridge_lang: crate::i18n::LangHandle,
    pub(crate) appearance_drafts: AppearanceDrafts,
    pub(crate) applied_mono: Option<String>,
    pub theme_preference: ThemePreference,
    /// Whether the left sidebar is shown (the titlebar toggle and ⌘B flip it).
    pub sidebar_open: bool,
    /// Preview only. A cancelled drag leaves the saved preference untouched.
    pub(crate) sidebar_drag_width: Option<f32>,
    pub(crate) sidebar_host_search: TextEdit,
    /// The shell dropdown menu that is open, if any.
    pub open_menu: Option<ShellMenu>,
    /// Workspace, pane (when split), source and drop target during a tab drag.
    pub(crate) tab_drag: Option<(String, Option<u64>, WorkspaceTabSlot, WorkspaceTabSlot)>,
    pub(crate) tab_wheel_scrolls:
        std::cell::RefCell<BTreeMap<String, Rc<Cell<crate::view::HorizontalWheelState>>>>,
    pub(crate) browsers: BTreeMap<String, crate::browser::BrowserState>,
    /// Workspace terminals: lists, streamed emulators and pane sizes.
    pub(crate) terminals: crate::terminal::Terminals,
    archived_browser_urls: BTreeMap<String, String>,
    pub(crate) browser_tabs: Rc<std::cell::RefCell<crate::browser_tabs::BrowserTabs>>,
    pub(crate) document_frames: crate::document_frame::DocumentFrames,
    /// Browser proxies by host server id; each stays alive while the state holds it.
    pub(crate) browser_proxies:
        BTreeMap<String, std::sync::Arc<crate::browser_proxy::host::HostBrowserProxy>>,
    /// Daemon features of remote hosts learned while reading their agents (browser routing).
    pub(crate) remote_host_features: BTreeMap<String, BTreeSet<String>>,
    /// When a saved or announced daemon config was last applied, by host.
    pub(crate) daemon_config_changed_at: BTreeMap<String, std::time::Instant>,
    /// Hosts whose restored browser tabs still need a proxy once features or connection state arrive (#652).
    pub(crate) pending_browser_proxy_hosts: BTreeSet<String>,
    /// Pending hosts whose handshake features were requested from the bridge (#652).
    pub(crate) pending_browser_proxy_feature_requests: BTreeSet<String>,
    pub(crate) browser_proxy_connect_listen: Option<crate::bridge::ConnectListen>,
    pub(crate) browser_proxy_server_id: Option<String>,
    pub(crate) browser_proxy_home: Option<std::path::PathBuf>,
    pub(crate) browser_webview_available: bool,
    pub(crate) browser_window_visible: bool,
    pub(crate) browser_overlay_visible: Cell<bool>,
    /// Whether the last frame had no room for the explorer beside the panes; `None` before one.
    pub(crate) narrow_window: Cell<Option<bool>>,
    browser_automation: crate::browser_automation::AutomationRunner,
    pub(crate) browser_ipc_inbox: Vec<(String, String)>,
    pub(crate) browser_page_loads: Vec<(String, String)>,
    pub(crate) service_url_prompt: Option<crate::sidebar_actions::ServiceUrlPrompt>,
    /// Split tree and focused pane for each workspace.
    pub workspace_tabs: BTreeMap<String, WorkspaceLayout>,
    /// The selected workspace's active tab.
    pub active_tab: ActiveTab,
    pub(crate) next_draft_id: u32,
    /// Projects the daemon knows, including those without workspaces.
    pub projects: Vec<ProjectInfo>,
    /// Sidebar groups (project keys, or `pinned`) whose "さらに表示" is expanded.
    pub expanded_groups: BTreeSet<String>,
    /// The open workspace row context menu.
    pub row_menu: Option<RowMenu>,
    pub(crate) pending_editors: Vec<Receiver<Result<(), String>>>,
    pub(crate) row_actions: crate::sidebar_rows::RowActions,
    pub(crate) labels: crate::sidebar_labels::Labels,
    pub(crate) archive: crate::sidebar_archive::ArchiveState,
    /// Workspaces whose pin change was sent and not yet answered.
    pub pin_pending: BTreeSet<String>,
    /// A workspace creation sent to the daemon and not yet answered (the project's key).
    pub creating_workspace: Option<String>,
    /// A created workspace to select, with a draft agent tab, once the directory lists it.
    pub open_created_workspace: Option<String>,
    /// Usage reports for the footer meters and the usage popover.
    pub usage_reports: Vec<UsageReportView>,
    /// Why the latest usage read failed, when it did.
    pub usage_error: Option<String>,
    /// The usage of each agent's account, read while its context window details are open.
    pub(crate) agent_usage: crate::agent_usage::AgentUsageStore,
    pub(crate) branch_switch: Option<BranchSwitch>,
    pub(crate) base_search: TextEdit,
    pub(crate) base_due: Option<std::time::Instant>,
    pub(crate) base_refs: crate::bridge::BranchReply<Vec<String>>,
    pub(crate) base_pending: Option<(String, String)>,
    pub(crate) base_error: Option<(String, String)>,
    /// The latest git action per workspace id.
    pub merge_toast: Option<(String, Option<f64>)>,
    pub git_actions: BTreeMap<String, GitActionState>,
    pub(crate) add_project_dialog: Option<crate::view::add_project::Form>,
    /// Editors the header's open-in-editor menu offers.
    pub editors: Vec<EditorTarget>,
    pub setup: SetupState,
    pub server_info: Option<ServerInfoView>,
    /// The managing daemon's handshake while another host's session is displayed.
    pub(crate) manager_server_info: Option<ServerInfoView>,
    /// The connected host whose session the window displays; `None` shows the manager.
    pub(crate) active_host: Option<String>,
    /// Sidebar directories of hosts that are not currently displayed, by server id.
    pub(crate) host_directories: BTreeMap<String, HostWorkspaceDirectory>,
    /// A workspace to select once the host switched to for it delivers its directory.
    pub(crate) pending_host_workspace: Option<PendingHostWorkspace>,
    pub(crate) pending_host_switch: Option<PendingHostSwitch>,
    next_host_switch: u64,
    pub(crate) support: crate::diagnostics::Support,
    pub(crate) host_name: TextEdit,
    pub connected_hosts: Vec<paseo_protocol::ConnectedHost>,
    /// Whether the first connected-host directory request has finished.
    pub(crate) connected_hosts_loaded: bool,
    pub managed_host: Option<String>,
    pub(crate) remote_settings: RemoteSettings,
    pub(crate) mcp: McpServers,
    /// The account section of the provider that settings shows.
    pub(crate) account: Option<Account>,
    pub(crate) account_views: u64,
    pub(crate) host_management: HostManagement,
    pub(crate) confirm_restart: bool,
    pub(crate) daemon_action: DaemonAction,
    /// Set by the restart acknowledgement while waiting for a fresh handshake.
    pub(crate) restart_deadline: Option<std::time::Instant>,
    /// The restart also closes the terminals, which the new daemon has to confirm.
    pub(crate) restart_closes_terminals: bool,
    /// The new daemon answered. It is asked about the terminals once it takes requests.
    pub(crate) restart_unconfirmed: bool,
    pub(crate) provider_generation: Cell<u64>,
    /// Pending writes by host. The flag records reads sent before acknowledgement.
    pub(crate) provider_writes: std::cell::RefCell<BTreeMap<String, bool>>,
    pub(crate) provider_settings: ProviderSettings,
    pub host_providers: Option<Result<Vec<HostProviderView>, String>>,
    pub(crate) editor_icons: BTreeMap<String, rune::Image>,
    pub(crate) editor_detection: Option<Receiver<Vec<EditorTarget>>>,
    pub(crate) loaded_editor_icons: usize,
    pub(crate) update: crate::updates::flow::AppUpdate,
    pub(crate) xcode_root: Option<String>,
    pub(crate) xcode_probe: Option<Receiver<bool>>,
    pub(crate) xcode_available: bool,
    /// The editor the open-in-editor primary half opens.
    pub preferred_editor: Option<String>,
    /// The 履歴 page's list.
    pub history: HistoryState,
    pub(crate) peer_senders: std::cell::RefCell<BTreeMap<(String, String), PeerLookup>>,
    pub(crate) avatars: std::cell::RefCell<crate::accounts::Avatars>,
    /// The accounts of the displayed host and of the host of the remote agent, by host.
    pub(crate) accounts: BTreeMap<String, Vec<paseo_protocol::AccessAccountEntry>>,
    pub schedules: crate::schedules::Schedules,
    pub(crate) timeline_pages: BTreeMap<String, TimelinePage>,
    next_timeline_request: u64,
    pub(crate) find: crate::find::Find,
    pub(crate) file_find: crate::file_find::FileFind,
    pub(crate) history_controls: HistoryControls,
    /// The remote agent view opened from a peer link, while shown.
    pub(crate) reviews: crate::review::Reviews,
    pub(crate) remote_agent: Option<RemoteAgentView>,
    /// Composer text of remote agents kept across view changes, by `(server_id, agent_id)`.
    remote_drafts: BTreeMap<(String, String), String>,
    /// The text and message id of the last failed remote send, by `(server_id, agent_id)`.
    remote_resends: BTreeMap<(String, String), RemoteResend>,
    /// Remote sends in flight, by `(server_id, agent_id)`, cleared by their reply even when
    /// the view has moved to another agent (#544).
    remote_sends: BTreeMap<(String, String), RemoteSend>,
    /// Remote permission responses in flight, keyed by `(server_id, agent_id, permission_id)`.
    pub(crate) remote_permission_responses: BTreeSet<RemotePermissionKey>,
    /// Remote permission card state, keyed apart from local permission drafts.
    remote_permission_drafts: BTreeMap<RemotePermissionKey, PermissionDraft>,
    next_remote_request: u64,
    /// A refresh asked for while a remote read was in flight, run once when it ends (#528).
    remote_agent_refresh_pending: bool,
    pub(crate) sidebar_archived: Vec<paseo_protocol::ArchivedWorkspacePayload>,
    pub(crate) sidebar_archive_background: bool,
    pub(crate) sidebar_archive_request:
        Option<HistoryReply<Vec<paseo_protocol::ArchivedWorkspacePayload>>>,
    /// The 検索 overlay, while open.
    pub command_center: Option<CommandCenter>,
    pub(crate) import_session: Option<crate::import_session::ImportSession>,
    pub(crate) import_generation: u64,
    pub(crate) import_supported: bool,
    pub(crate) import_search: bool,
    pub(crate) imported_agent: Option<String>,
    /// Sent prompt bodies measured taller than the preview limit.
    pub(crate) overflowing_prompts: BTreeSet<String>,
    /// Timeline disclosures the user expanded, by key.
    pub timeline_expanded: BTreeSet<String>,
    pub(crate) timeline_copy: crate::view::session::CopyFeedback,
    pub(crate) turn_overlay: turn_overlay::TurnOverlay,
    pub(crate) pending_fork: Option<PendingFork>,
    /// A reply link waiting on a daemon directory probe or suffix lookup.
    pub(crate) pending_timeline_link: Option<crate::sidebar_actions::PendingTimelineLink>,
    pub(crate) next_timeline_link_generation: u64,
    /// The menu open on a reply link.
    pub(crate) link_menu: Option<crate::link_menu::LinkMenu>,
    /// The link asking whether another application may open it.
    pub(crate) external_link: Option<crate::external_links::ExternalLink>,
    /// What a link's menu puts on the clipboard, once its path is known.
    pub(crate) link_copy: Option<String>,
    pub(crate) supports_rewind: bool,
    pub(crate) pending_rewinds: BTreeMap<String, rewind::PendingRewind>,
    /// Completions that raced the first page or the agent directory.
    pending_metrics: std::collections::VecDeque<(String, String, Vec<AgentMetric>)>,
    /// Same-epoch replacement tails may lack live metrics. Keep them by cursor until the page arrives.
    replaced_metrics: BTreeMap<String, BTreeMap<(String, u64), Vec<AgentMetric>>>,
    /// The wall-clock second (Unix) the running turn's elapsed time was last drawn at.
    pub(crate) sidebar_now_ms: i64,
    pub(crate) elapsed_second: i64,
    pub(crate) mock_clock: u32,
    /// Whether workspace/agent data comes from the live daemon bridge rather than mock state.
    pub live_mode: bool,
    /// A new window's one-shot target, resolved against its own directory.
    pub(crate) initial_project: Option<ProjectWindowTarget>,
    pub(crate) pending_agent_link: Option<crate::internal_link::AgentLink>,
    pub(crate) opened_plugin_notification: Option<crate::plugin_notifications::OpenedNotification>,
    pub(crate) directory_loaded: bool,
    /// Set until the host has listed its own workspaces.
    pub(crate) saved_directory: Option<navigation::SavedDirectory>,
    pub(crate) attention: crate::notifications::Attention,
    /// UI → bridge command channel required by the live desktop bridge.
    pub(crate) bridge_commands: Option<Sender<BridgeCommand>>,
    split_timelines: Option<ViewedAgents>,
    pub(crate) bridge_events: Option<Receiver<BridgeEvent>>,
    pub(crate) bridge_done: Option<Receiver<()>>,
    /// The composer's attachments, draft configs, optimistic control changes and catalogue.
    pub compose: ComposerStore,
    pub(crate) dialogs: crate::file_dialog::Dialogs,
    next_timeline_seq: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Onboarding {
    Pending,
    Hidden,
    Appearance,
    Providers,
    Projects,
}

impl State {
    pub(crate) fn onboarding_decision(&self) -> Onboarding {
        if self.onboarding != Onboarding::Pending
            || !self.live_mode
            || !self.is_connected()
            || !self.projects_loaded
        {
            return self.onboarding;
        }
        if self.projects.is_empty() && self.prefs.get(crate::preferences::ONBOARDING_KEY).is_none()
        {
            Onboarding::Appearance
        } else {
            Onboarding::Hidden
        }
    }
}

impl Default for State {
    fn default() -> Self {
        let mut state = Self {
            connection: ConnectionStatus::Connected {
                endpoint: "local mock endpoint".to_owned(),
            },
            workspaces: vec![
                Workspace {
                    id: "ws-paseo".to_owned(),
                    status_entered_at: Some("2026-12-15T11:55:00Z".into()),
                    name: "fix-bookmarks-author-acct".to_owned(),
                    title: Some("Fix Krile Query bookmarks author.acct filtering".to_owned()),
                    branch: Some("main".to_owned()),
                    diff_stat: Some(DiffStat {
                        additions: 11,
                        deletions: 1,
                    }),
                    git: Some(GitSummary {
                        is_dirty: false,
                        ahead: Some(1),
                        behind: Some(0),
                        ahead_of_base: 3,
                        has_remote: true,
                        is_paseo_owned_worktree: false,
                        ..GitSummary::default()
                    }),
                    created_at: Some("2026-12-11T09:00:00Z".to_owned()),
                    agents: vec![
                        AgentSession {
                            id: "agent-claude".to_owned(),
                            title: "Bookmarks author.acct filter".to_owned(),
                            provider: "Claude Code".to_owned(),
                            status: AgentStatus::Idle,
                            pending_permissions: PendingPermissions::default(),
                            timeline: mock_claude_timeline(),
                            activity_at: "2026-12-11T09:42:00Z".to_owned(),
                            config: composer::mock_agent_config("high", false, false),
                            ..AgentSession::default()
                        },
                        AgentSession {
                            id: "agent-review".to_owned(),
                            title: "Bookmarks filter review".to_owned(),
                            provider: "Codex".to_owned(),
                            status: AgentStatus::Idle,
                            pending_permissions: PendingPermissions::default(),
                            timeline: vec![entry(
                                "entry-4",
                                TimelineKind::Assistant,
                                "Codex",
                                "Review notes for the bookmarks filter fix will appear here.",
                                "09:36",
                                false,
                            )],
                            activity_at: "2026-12-11T09:36:00Z".to_owned(),
                            ..AgentSession::default()
                        },
                    ],
                    ..mock_workspace("proj-awayuki", "awayuki-desktop")
                },
                Workspace {
                    id: "ws-plugins".to_owned(),
                    name: "Counter panel probe".to_owned(),
                    title: Some("Debug frontend rendering crash".to_owned()),
                    branch: Some("main".to_owned()),
                    server_status: StatusBucket::Running,
                    diff_stat: Some(DiffStat {
                        additions: 11,
                        deletions: 1,
                    }),
                    created_at: Some("2026-12-11T10:00:00Z".to_owned()),
                    path: "tests/fixtures/upstream/plugin-examples".to_owned(),
                    agents: vec![AgentSession {
                        id: "agent-counter".to_owned(),
                        title: "Counter panel probe".to_owned(),
                        provider: "Claude Code".to_owned(),
                        status: AgentStatus::Idle,
                        pending_permissions: PendingPermissions::default(),
                        timeline: vec![entry(
                            "entry-5",
                            TimelineKind::System,
                            "System",
                            "This workspace exists so navigation selection is testable without a daemon.",
                            "09:30",
                            false,
                        )],
                        config: composer::mock_agent_config("medium", false, false),
                        ..AgentSession::default()
                    }],
                    ..mock_workspace("proj-awayuki", "awayuki-desktop")
                },
                Workspace {
                    id: "ws-awayuki-spec".to_owned(),
                    name: "awaiting-task-specification".to_owned(),
                    title: Some("Awaiting task specification".to_owned()),
                    branch: Some("feature/linux-desktop-build".to_owned()),
                    pull_request: Some(mock_pull_request(366)),
                    diff_stat: Some(DiffStat {
                        additions: 11,
                        deletions: 1,
                    }),
                    created_at: Some("2026-12-10T12:00:00Z".to_owned()),
                    ..mock_workspace("proj-awayuki", "awayuki-desktop")
                },
                Workspace {
                    id: "ws-awayuki-main".to_owned(),
                    name: "main".to_owned(),
                    branch: Some("main".to_owned()),
                    diff_stat: Some(DiffStat {
                        additions: 11,
                        deletions: 1,
                    }),
                    created_at: Some("2026-12-09T08:00:00Z".to_owned()),
                    ..mock_workspace("proj-awayuki", "awayuki-desktop")
                },
                Workspace {
                    id: "ws-archlinux".to_owned(),
                    name: "home-develop-archlinux".to_owned(),
                    branch: Some("main".to_owned()),
                    pinned_at: Some("2026-12-01T00:00:00Z".to_owned()),
                    diff_stat: Some(DiffStat {
                        additions: 11,
                        deletions: 1,
                    }),
                    created_at: Some("2026-11-20T08:00:00Z".to_owned()),
                    ..mock_workspace("proj-tsukumo", "tsukumo")
                },
                Workspace {
                    id: "ws-dotfiles".to_owned(),
                    name: "master".to_owned(),
                    title: Some("Add Herdr and OpenCode integration".to_owned()),
                    branch: Some("master".to_owned()),
                    diff_stat: Some(DiffStat {
                        additions: 18,
                        deletions: 3,
                    }),
                    created_at: Some("2026-12-08T08:00:00Z".to_owned()),
                    ..mock_workspace("proj-dotfiles", ".dotfiles")
                },
                Workspace {
                    id: "ws-paon-emoji".to_owned(),
                    name: "develop".to_owned(),
                    title: Some("Fix custom emoji upload authentication".to_owned()),
                    branch: Some("develop".to_owned()),
                    created_at: Some("2026-12-07T08:00:00Z".to_owned()),
                    ..mock_workspace("proj-paon", "paon")
                },
                Workspace {
                    id: "ws-paon-queue".to_owned(),
                    name: "develop-2".to_owned(),
                    title: Some("Create dedicated deletion queue".to_owned()),
                    branch: Some("develop".to_owned()),
                    created_at: Some("2026-12-06T08:00:00Z".to_owned()),
                    ..mock_workspace("proj-paon", "paon")
                },
                Workspace {
                    id: "ws-libesim-317".to_owned(),
                    name: "feature/libesim-317-tenant-isolation".to_owned(),
                    title: Some("Implement LIBESIM-317 tenant isolation".to_owned()),
                    branch: Some("feature/libesim-317-tenant-isolation".to_owned()),
                    pull_request: Some(mock_pull_request(371)),
                    created_at: Some("2026-12-05T08:00:00Z".to_owned()),
                    kind: WorkspaceKind::Worktree,
                    ..mock_workspace("proj-libesim", "libesim")
                },
                Workspace {
                    id: "ws-libesim-318".to_owned(),
                    name: "feature/libesim-318-pgp-key-rotation".to_owned(),
                    title: Some("Implement LIBESIM-318 PGP key rotation".to_owned()),
                    branch: Some("feature/libesim-318-pgp-key-rotation".to_owned()),
                    pull_request: Some(mock_pull_request(357)),
                    server_status: StatusBucket::Attention,
                    created_at: Some("2026-12-04T08:00:00Z".to_owned()),
                    kind: WorkspaceKind::Worktree,
                    ..mock_workspace("proj-libesim", "libesim")
                },
            ],
            selected_workspace: "ws-paseo".to_owned(),
            selected_agent: "agent-claude".to_owned(),
            composer: TextEdit::new(""),
            composer_drafts: BTreeMap::new(),
            parked_composers: BTreeMap::new(),
            draft_server: None,
            draft_deadline: None,
            recalled_prompt: None,
            composer_owner: Some(ComposerDraftKey::new("ws-paseo", "agent-claude")),
            pending_permission: None,
            permission_responses: BTreeSet::new(),
            permission_drafts: BTreeMap::new(),
            permission_render_target: std::cell::RefCell::new(None),
            plugins: vec![PluginInstallation {
                id: "local-example".to_owned(),
                registry_id: None,
                title: "Local example".to_owned(),
                version: "0.1.0".to_owned(),
                source: "plugin-examples/local-plugin".to_owned(),
                enabled: true,
                required: false,
                status: PluginStatus::Running,
                directory: "plugin-examples/local-plugin".to_owned(),
                error: None,
                description: None,
                icon: None,
                media: Vec::new(),
            }],
            selected_plugin: "local-example".to_owned(),
            plugin_page: false,
            plugin_listing: None,
            plugin_page_tab: PluginPageTab::Settings,
            plugin_registry_details: BTreeMap::new(),
            plugin_registry_detail_pending: BTreeSet::new(),
            selected_settings_screen: None,
            mounted_settings_screen: None,
            plugin_tab: PluginTab::Installed,
            plugin_tab_chosen: false,
            plugin_search: TextEdit::new(""),
            plugin_descriptions: BTreeMap::new(),
            client_plugins: BTreeSet::new(),
            plugin_text_inputs: BTreeMap::new(),
            plugin_select_open: None,
            plugin_browse: PluginBrowse::default(),
            plugin_ui_revision: Cell::new(0),
            plugin_approval_queue: Vec::new(),
            plugin_approval_next_id: 1,
            plugin_approval_completed: 0,
            confirm_plugin_approval_bypass: false,
            plugin_registry: None,
            plugin_categories: Vec::new(),
            plugins_enabled: None,
            plugin_updates: Default::default(),
            plugin_update_preview_pending: false,
            plugin_update_preview_error: None,
            plugin_update_pending: false,
            pending_plugin_removal: None,
            plugin_busy: false,
            plugin_error: None,
            plugin_actions: BTreeMap::new(),
            plugin_logs: BTreeMap::new(),
            plugin_log_states: BTreeMap::new(),
            plugin_icons: Default::default(),
            explorer_open: false,
            explorer_on_workspace_page: true,
            explorers: Default::default(),
            explorer_generation: 0,
            quit_guard: Default::default(),
            quit_confirmation: None,
            files: Default::default(),
            vim: Default::default(),
            file_discard: None,
            explorer_discard: None,
            file_events: None,
            explorer_agent_tabs: BTreeMap::new(),
            explorer_panels: BTreeMap::new(),
            plugin_rows: Default::default(),
            timeline_transforms: Default::default(),
            plugin_navigation: std::cell::RefCell::new((
                true,
                None,
                BTreeSet::new(),
                SidebarViewMount::default(),
            )),
            plugins_listed: false,
            plugin_compact: Default::default(),
            plugin_pills: Default::default(),
            plugin_controls: Default::default(),
            file_panels: Default::default(),
            plugin_theme: Default::default(),
            requested_rows: Default::default(),
            plugin_runtime_details: BTreeMap::new(),
            plugin_back_stack: Vec::new(),
            plugin_surfaces: Vec::new(),
            plugin_runtime_snapshots: Vec::new(),
            counter: PluginCounterState {
                value: 0,
                handled_by: None,
            },
            visible_error: None,
            refusal: None,
            outgoing_actions: Vec::new(),
            plugin_events: Vec::new(),
            page: Page::Workspace,
            settings_section: SettingsSection::General,
            settings_list: false,
            shortcut_capture: None,
            shortcut_pending: None,
            shortcut_mismatch: false,
            plugin_runs: 0,
            plugin_key: None,
            prefs: PreferenceStore::in_memory(),
            provider_cache: PreferenceStore::in_memory(),
            sidebar_layout: Default::default(),
            sidebar_menu: Default::default(),
            sidebar_order: Default::default(),
            sidebar_drop: None,
            badge_hold: Default::default(),
            sidebar_numbers: false,
            onboarding: Onboarding::Pending,
            projects_loaded: false,
            settings: AppSettings::default(),
            bridge_lang: Default::default(),
            appearance_drafts: AppearanceDrafts::from(&AppSettings::default()),
            applied_mono: None,
            theme_preference: ThemePreference::System,
            sidebar_open: true,
            sidebar_drag_width: None,
            sidebar_host_search: TextEdit::new(""),
            open_menu: None,
            switcher: None,
            layout: Default::default(),
            tab_drag: None,
            tab_wheel_scrolls: Default::default(),
            browsers: BTreeMap::new(),
            terminals: Default::default(),
            archived_browser_urls: BTreeMap::new(),
            browser_tabs: Default::default(),
            document_frames: Default::default(),
            browser_proxies: BTreeMap::new(),
            browser_proxy_connect_listen: None,
            browser_proxy_server_id: None,
            browser_proxy_home: None,
            browser_webview_available: false,
            browser_window_visible: true,
            browser_overlay_visible: Cell::new(false),
            narrow_window: Cell::new(None),
            browser_automation: Default::default(),
            browser_ipc_inbox: Vec::new(),
            browser_page_loads: Vec::new(),
            service_url_prompt: None,
            workspace_tabs: BTreeMap::new(),
            active_tab: ActiveTab::Agent,
            next_draft_id: 1,
            projects: vec![
                ProjectInfo {
                    id: "proj-saidebar".to_owned(),
                    name: "saidebar".to_owned(),
                    root_path: "/workspaces/saidebar".to_owned(),
                    view_key: String::new(),
                    non_git: false,
                },
                ProjectInfo {
                    id: "proj-darwind".to_owned(),
                    name: "darwind".to_owned(),
                    root_path: "/workspaces/darwind".to_owned(),
                    view_key: String::new(),
                    non_git: false,
                },
            ],
            expanded_groups: BTreeSet::new(),
            row_menu: None,
            closed_child_tabs: BTreeSet::new(),
            tab_parents: Vec::new(),
            pending_archives: BTreeMap::new(),
            archived_until_removed: BTreeSet::new(),
            tab_actions: Default::default(),
            pending_editors: Vec::new(),
            row_actions: crate::sidebar_rows::RowActions::mock(),
            labels: Default::default(),
            archive: Default::default(),
            pin_pending: BTreeSet::new(),
            creating_workspace: None,
            open_created_workspace: None,
            usage_reports: mock_usage_reports(),
            usage_error: None,
            agent_usage: Default::default(),
            branch_switch: None,
            base_search: Default::default(),
            base_due: None,
            base_refs: Default::default(),
            base_pending: None,
            base_error: None,
            merge_toast: None,
            git_actions: BTreeMap::new(),
            add_project_dialog: None,
            editors: mock_editors(),
            setup: SetupState::default(),
            server_info: None,
            manager_server_info: None,
            active_host: None,
            host_directories: BTreeMap::new(),
            remote_host_features: BTreeMap::new(),
            daemon_config_changed_at: BTreeMap::new(),
            pending_browser_proxy_hosts: BTreeSet::new(),
            pending_browser_proxy_feature_requests: BTreeSet::new(),
            pending_host_workspace: None,
            pending_host_switch: None,
            next_host_switch: 1,
            support: Default::default(),
            host_name: TextEdit::new(""),
            connected_hosts: Vec::new(),
            connected_hosts_loaded: false,
            managed_host: None,
            remote_settings: RemoteSettings::default(),
            mcp: McpServers::default(),
            account: None,
            account_views: 0,
            host_management: HostManagement::default(),
            confirm_restart: false,
            daemon_action: DaemonAction::Idle,
            restart_deadline: None,
            restart_closes_terminals: false,
            restart_unconfirmed: false,
            provider_generation: Cell::new(0),
            provider_writes: Default::default(),
            provider_settings: ProviderSettings::default(),
            host_providers: None,
            editor_icons: BTreeMap::new(),
            editor_detection: None,
            loaded_editor_icons: 0,
            update: Default::default(),
            xcode_root: None,
            xcode_probe: None,
            xcode_available: false,
            preferred_editor: Some("vscode".to_owned()),
            history: HistoryState::NotLoaded,
            peer_senders: Default::default(),
            avatars: Default::default(),
            accounts: BTreeMap::new(),
            schedules: crate::schedules::Schedules::default(),
            timeline_pages: BTreeMap::new(),
            next_timeline_request: 0,
            find: Default::default(),
            file_find: Default::default(),
            history_controls: Default::default(),
            reviews: Default::default(),
            remote_agent: None,
            remote_drafts: BTreeMap::new(),
            remote_resends: BTreeMap::new(),
            remote_sends: BTreeMap::new(),
            remote_permission_responses: BTreeSet::new(),
            remote_permission_drafts: BTreeMap::new(),
            next_remote_request: 0,
            remote_agent_refresh_pending: false,
            sidebar_archived: Vec::new(),
            sidebar_archive_background: false,
            sidebar_archive_request: None,
            command_center: None,
            import_session: None,
            import_generation: 0,
            import_supported: false,
            import_search: false,
            imported_agent: None,
            overflowing_prompts: BTreeSet::new(),
            timeline_expanded: BTreeSet::new(),
            timeline_copy: Default::default(),
            turn_overlay: Default::default(),
            pending_fork: None,
            pending_timeline_link: None,
            next_timeline_link_generation: 1 << 40,
            link_menu: None,
            external_link: None,
            link_copy: None,
            supports_rewind: false,
            pending_rewinds: BTreeMap::new(),
            pending_metrics: Default::default(),
            replaced_metrics: Default::default(),
            sidebar_now_ms: 1_797_336_000_000, // Fixed mock clock, 2026-12-15 noon UTC.
            elapsed_second: 0,
            mock_clock: 0,
            live_mode: false,
            initial_project: None,
            pending_agent_link: None,
            opened_plugin_notification: None,
            directory_loaded: false,
            saved_directory: None,
            attention: Default::default(),
            tracks: Default::default(),
            plugin_hover_points: BTreeMap::new(),
            plugin_pointer: None,
            chats: Default::default(),
            forge_search: false,
            queue_supported: false,
            queues: Default::default(),
            bridge_commands: None,
            split_timelines: None,
            bridge_events: None,
            bridge_done: None,
            compose: ComposerStore::mock(),
            dialogs: Default::default(),
            next_timeline_seq: 6,
        };
        state.reconcile_workspace_tabs();
        state.visit_workspace();
        state
    }
}

impl State {
    pub(crate) fn for_project_window(project_id: String, workspace_id: Option<String>) -> Self {
        Self {
            initial_project: Some(ProjectWindowTarget {
                project_id,
                workspace_id,
            }),
            ..Self::default()
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
    }

    pub(crate) fn tab_wheel_scroll(
        &self,
        key: &str,
    ) -> Rc<Cell<crate::view::HorizontalWheelState>> {
        self.tab_wheel_scrolls
            .borrow_mut()
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    /// Clears deterministic mock session data before the first live daemon projection arrives.
    pub(crate) fn enter_live_mode(&mut self) {
        self.live_mode = true;
        self.explorer_open = false;
        self.explorers.clear();
        self.files.clear();
        self.publish_unsaved();
        self.explorer_agent_tabs.clear();
        self.explorer_panels.clear();
        self.connection = ConnectionStatus::Connecting {
            endpoint: "local daemon".to_owned(),
        };
        self.workspaces.clear();
        self.selected_workspace.clear();
        self.selected_agent.clear();
        self.composer.clear();
        self.composer_drafts.clear();
        self.parked_composers.clear();
        self.compose.fullscreen_owners.clear();
        self.composer_owner = None;
        self.remote_drafts.clear();
        self.remote_resends.clear();
        self.remote_sends.clear();
        self.remote_permission_responses.clear();
        self.remote_permission_drafts.clear();
        self.pending_permission = None;
        self.permission_responses.clear();
        self.permission_drafts.clear();
        self.plugins.clear();
        self.selected_plugin.clear();
        self.plugin_actions.clear();
        self.plugin_logs.clear();
        self.plugin_log_states.clear();
        self.clear_plugin_snapshots();
        self.plugin_runtime_details.clear();
        self.mounted_settings_screen = None;
        self.counter = PluginCounterState {
            value: 0,
            handled_by: None,
        };
        self.visible_error = None;
        self.outgoing_actions.clear();
        self.plugin_events.clear();
        self.open_menu = None;
        self.workspace_tabs.clear();
        self.clear_browser_tabs();
        self.layout = Default::default();
        self.active_tab = ActiveTab::Agent;
        self.next_timeline_seq = 1;
        self.projects.clear();
        self.row_menu = None;
        self.row_actions = Default::default();
        self.labels = Default::default();
        self.archive = Default::default();
        self.pin_pending.clear();
        self.creating_workspace = None;
        self.open_created_workspace = None;
        self.usage_reports.clear();
        self.usage_error = None;
        self.agent_usage.clear();
        self.git_actions.clear();
        self.branch_switch = None;
        self.history = HistoryState::NotLoaded;
        self.timeline_pages.clear();
        self.find = Default::default();
        self.history_controls = Default::default();
        self.sidebar_archived.clear();
        self.sidebar_archive_request = None;
        self.command_center = None;
        self.compose.reset_for_live();
    }

    /// The connection dropped: sidebar requests in flight will not be answered.
    pub(crate) fn fail_in_flight_sidebar_requests(&mut self, reason: &str) {
        let message = tr(self.settings.lang(), "ホストとの接続が切れました").to_owned();
        // A disconnect keeps a queued remote refresh so it can run once the host is back (#547).
        self.fail_remote_agent_read(message.clone(), true);
        self.fail_remote_message_send(message);
        self.remote_permission_responses.clear();
        self.remote_agent_disconnected();
        self.branch_switch = None;
        self.agent_usage.clear();
        crate::sidebar_rows::disconnect(self);
        self.find.disconnected();
        self.flush_saved_timelines();
        for page in self.timeline_pages.values_mut() {
            page.history_ready = false;
            page.jump = None;
            page.prompt_request = None;
            page.older_request = None;
            page.forget_viewports();
            if page.load == TimelineLoad::Retrying {
                page.load = TimelineLoad::Failed;
            } else if page.load == TimelineLoad::Loading {
                page.load = TimelineLoad::Idle;
            }
        }
        self.pin_pending.clear();
        if self.creating_workspace.take().is_some() {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), "ワークスペースを作成できませんでした").to_owned(),
                message: trf(
                    self.settings.lang(),
                    "デーモンとの接続が切れました: {0}",
                    &[reason],
                ),
            });
        }
        self.history_controls.request = None;
        self.history_controls.due = None;
        self.history_controls.recovery = Default::default();
        self.sidebar_archived.clear();
        self.sidebar_archive_request = None;
        self.history_controls.archived_request = None;
        self.history_controls.archived_workspace = None;
        if self.history_controls.reopening.take().is_some() {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), "エージェントを開けませんでした").into(),
                message: reason.to_owned(),
            });
        }
        if matches!(self.history, HistoryState::Loading) {
            self.history = HistoryState::Failed(trf(
                self.settings.lang(),
                "デーモンとの接続が切れました: {0}",
                &[reason],
            ));
        }
        if let Some((workspace_id, _)) = &self.base_pending {
            let workspace_id = workspace_id.clone();
            let message = trf(
                self.settings.lang(),
                "デーモンとの接続が切れました: {0}",
                &[reason],
            );
            crate::sidebar_actions::finish_git_action(
                self,
                &workspace_id,
                GitAction::SetBase,
                Some(message),
            );
        }
        let mut lost_git_action = None;
        self.git_actions.retain(|_, entry| {
            let pending = entry.status == GitActionStatus::Pending;
            if pending {
                lost_git_action = Some(entry.action);
            }
            !pending
        });
        if let Some(action) = lost_git_action {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), action.failure_title()).to_owned(),
                message: trf(
                    self.settings.lang(),
                    "デーモンとの接続が切れました: {0}",
                    &[reason],
                ),
            });
        }
    }

    /// Sends the current agent selection to the bridge when live mode is active.
    pub(crate) fn notify_selected_agent(&mut self) {
        self.reconcile_maximized_pane();
        self.cancel_inactive_navigation();
        if !self.live_mode {
            return;
        }
        self.sync_timeline_selection(true);
        self.refresh_tracks();
    }

    /// Split panes can also change via a background agent creation, a restored layout
    /// or a switch to a non-agent tab. Send the whole selection atomically.
    fn sync_timeline_selection(&mut self, notify_single: bool) {
        let Some(commands) = &self.bridge_commands else {
            return;
        };
        let split = self
            .selected_workspace_layout()
            .filter(|layout| matches!(layout.root, SplitNode::Group { .. }));
        let mut visible = self.chats.agents();
        if split.is_some() || !visible.is_empty() {
            let focused = match (self.chat_composer_key(), split) {
                (Some(key), _) => Some(key.agent_id),
                (None, Some(layout)) => layout
                    .focused()
                    .selected
                    .as_ref()
                    .and_then(WorkspaceTabSlot::listed_agent)
                    .map(str::to_owned),
                (None, None) => self
                    .selected_agent()
                    .map(|agent| agent.id.clone())
                    .filter(|id| !id.is_empty()),
            };
            if split.is_some() {
                visible.extend(self.visible_agent_ids().map(str::to_owned));
            } else if let Some(agent) = self.selected_agent().filter(|agent| !agent.id.is_empty()) {
                visible.insert(agent.id.clone());
            }
            let viewed = ViewedAgents { focused, visible };
            if self.split_timelines.as_ref() != Some(&viewed) {
                let _ = commands.send(BridgeCommand::ViewAgents(viewed.clone()));
                self.split_timelines = Some(viewed);
                self.prune_unfocused_additions();
            }
        } else if self.split_timelines.take().is_some() || notify_single {
            let _ = commands.send(
                match self.selected_agent().filter(|agent| !agent.id.is_empty()) {
                    Some(agent) => BridgeCommand::SelectAgent {
                        agent_id: agent.id.clone(),
                    },
                    None => BridgeCommand::DeselectAgent,
                },
            );
            self.prune_unfocused_additions();
        }
    }

    pub(crate) fn focused_queue_agent(&self) -> Option<&str> {
        match &self.split_timelines {
            Some(viewed) => viewed.focused.as_deref(),
            None => self.selected_agent().map(|agent| agent.id.as_str()),
        }
    }

    /// The listing whose page is open, when it is not an installed plugin's.
    pub(crate) fn open_listing(&self) -> Option<&str> {
        self.plugin_listing.as_deref().filter(|_| self.plugin_page)
    }

    pub(crate) fn plugin_settings_screens(&self) -> Vec<&PluginWorkspacePanelSnapshot> {
        self.plugin_runtime_snapshots
            .iter()
            .filter(|_| self.open_listing().is_none())
            .filter(|runtime| runtime.plugin_id == self.selected_plugin)
            .flat_map(|runtime| &runtime.panels)
            .filter(|panel| panel.location == "settings")
            .collect()
    }

    pub(crate) fn active_settings_screen(&self) -> Option<&PluginWorkspacePanelSnapshot> {
        let screens = self.plugin_settings_screens();
        screens
            .iter()
            .copied()
            .find(|screen| {
                self.selected_settings_screen
                    .as_ref()
                    .is_some_and(|(plugin, id)| {
                        plugin == &screen.plugin_id && id == &screen.panel_id
                    })
            })
            .or_else(|| screens.first().copied())
    }

    pub(crate) fn select_settings_screen(&mut self, id: String) {
        self.selected_settings_screen = Some((self.selected_plugin.clone(), id));
        self.plugin_select_open = None;
        self.plugin_ui_revision
            .set(self.plugin_ui_revision.get().wrapping_add(1));
        self.sync_settings_screen();
    }

    pub(crate) fn sync_settings_screen(&mut self) {
        self.sync_changes();
        let visible = self.page == Page::Settings
            && self.settings_section == SettingsSection::Plugins
            && self.plugin_page
            && self.managed_host.is_none()
            && self.plugins_enabled != Some(false)
            // The plugin page is its own route upstream, so the Installed search does not
            // hide its settings screen.
            && self
                .plugins
                .iter()
                .any(|plugin| plugin.enabled && plugin.id == self.selected_plugin);
        let next = self
            .active_settings_screen()
            .filter(|_| visible)
            .map(|screen| (screen.plugin_id.clone(), screen.panel_id.clone()));
        if next != self.mounted_settings_screen {
            self.mounted_settings_screen = next;
            self.notify_plugin_workspace();
        }
    }

    pub(crate) fn open_plugin_screen(&mut self, route: PluginScreenRoute) {
        self.row_menu = None;
        self.open_menu = None;
        let page = Page::PluginScreen(route);
        // Pressing the shown page's row again must not make closing it reopen it.
        if self.page == page {
            return;
        }
        if !matches!(self.page, Page::PluginScreen(_)) {
            self.plugin_back_stack.clear();
        }
        self.close_remote_agent();
        self.plugin_back_stack
            .push(std::mem::replace(&mut self.page, page));
        self.sync_settings_screen();
    }

    pub(crate) fn close_plugin_screen(&mut self) {
        self.page = self.plugin_back_stack.pop().unwrap_or_default();
        self.sync_settings_screen();
    }

    pub(crate) fn clear_plugin_snapshots(&mut self) {
        self.plugin_compact.set(false);
        self.close_plugin_pill();
        self.plugin_pills.reset();
        self.plugin_runtime_snapshots.clear();
        self.reset_file_panels();
        self.plugin_surfaces.clear();
        self.plugins_listed = false;
        self.plugin_back_stack.clear();
        self.plugin_text_inputs.clear();
        self.plugin_select_open = None;
        self.clear_plugin_approval_pending();
    }

    /// Drops transient queued prompts without forgetting saved decisions (upstream
    /// `clearHostPending`).
    fn clear_plugin_approval_pending(&mut self) {
        self.plugin_approval_queue.clear();
        self.plugin_approval_completed = 0;
    }

    pub(crate) fn sync_plugin_layout(&self, width: f32) {
        let compact = crate::view::is_compact(width);
        if self.plugin_compact.get() != compact
            && self.is_connected()
            && (matches!(self.page, Page::PluginScreen(_)) || !self.plugin_surfaces.is_empty())
            && let Some(commands) = &self.bridge_commands
            && commands.send(BridgeCommand::PluginCompact(compact)).is_ok()
        {
            self.plugin_compact.set(compact);
        }
    }

    /// Reconcile page and layout changes even when no workspace is selected.
    pub(crate) fn sync_plugin_navigation(&self, sidebar_visible: bool) {
        let Some(commands) = &self.bridge_commands else {
            return;
        };
        let current = match &self.page {
            Page::PluginScreen(route) => Some(route),
            _ => None,
        };
        let hidden_items = self.settings.hidden_sidebar_items();
        let sidebar_view = self.sidebar_view_mount();
        let mut previous = self.plugin_navigation.borrow_mut();
        if previous.0 == sidebar_visible
            && previous.1.as_ref() == current
            && previous.2 == hidden_items
            && previous.3 == sidebar_view
        {
            return;
        }
        if current.is_none()
            && previous.1.is_none()
            // Sent ahead of the plugins, so that a hidden item never runs.
            && previous.2 == hidden_items
            && previous.3 == sidebar_view
            && !self
                .plugin_surfaces
                .iter()
                .any(|panel| crate::plugin_panel::is_sidebar(&panel.location))
        {
            return;
        }
        if commands
            .send(BridgeCommand::PluginNavigation {
                sidebar_visible,
                current_screen: current.cloned(),
                hidden_items: hidden_items.clone(),
                sidebar_view: sidebar_view.clone(),
            })
            .is_ok()
        {
            *previous = (
                sidebar_visible,
                current.cloned(),
                hidden_items,
                sidebar_view,
            );
        }
    }

    /// Sends the selected workspace identity used as plugin-panel render input. This carries
    /// only owned identifiers and is safe to drop while disconnected; connection and directory
    /// events re-send it.
    pub(crate) fn notify_plugin_workspace(&self) {
        if !self.live_mode {
            return;
        }
        let Some(commands) = &self.bridge_commands else {
            return;
        };
        let mut open_panels = BTreeSet::new();
        let mut workspace_id = String::new();
        let mut workspace_name = String::new();
        if let Some(workspace) = self.selected_workspace() {
            workspace_id.clone_from(&workspace.id);
            workspace_name.clone_from(&workspace.name);
            for slot in self
                .selected_workspace_layout()
                .into_iter()
                .flat_map(|l| l.panes())
                .flat_map(|(p, _)| &p.slots)
            {
                if let WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel {
                    plugin_id,
                    panel_id,
                    agent_id,
                }) = slot
                {
                    let target = PluginPanelTarget {
                        panel_id: panel_id.clone(),
                        agent_id: agent_id.clone(),
                    };
                    open_panels.insert((plugin_id.clone(), target, "workspace".into()));
                }
            }
            if self.page == Page::Workspace && self.explorer_open {
                for (plugin, target) in self.open_explorer_agent_tabs() {
                    open_panels.insert((plugin.clone(), target.clone(), "explorer".into()));
                }
                if let crate::explorer::ExplorerTab::Plugin {
                    plugin_id,
                    panel_id,
                    agent_id: None,
                } = self.explorer_tab()
                {
                    open_panels.insert((plugin_id, panel_id.as_str().into(), "explorer".into()));
                }
            }
        }
        if let Some((plugin, screen)) = &self.mounted_settings_screen {
            open_panels.insert((plugin.clone(), screen.as_str().into(), "settings".into()));
        }
        let _ = commands.send(BridgeCommand::PluginWorkspaceInput {
            theme: self.plugin_theme.get(),
            host_label: displayed_host_label(self),
            workspace_id,
            workspace_name,
            open_panels,
        });
    }

    /// Queues one nonblocking log read for a live plugin. The request is UI state only until the
    /// bridge accepts it; no daemon or plugin work happens on this thread.
    fn request_plugin_logs(&mut self, plugin_id: &str) {
        if !self.live_mode || !self.is_connected() {
            return;
        }
        if self.plugin_log_states.get(plugin_id) == Some(&PluginLogRequestState::Loading) {
            return;
        }
        let sent = self.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::FetchPluginLogs {
                    plugin_id: plugin_id.to_owned(),
                })
                .is_ok()
        });
        if sent {
            self.plugin_log_states
                .insert(plugin_id.to_owned(), PluginLogRequestState::Loading);
        } else {
            self.plugin_log_states.insert(
                plugin_id.to_owned(),
                PluginLogRequestState::Failed {
                    code: None,
                    message: tr(self.settings.lang(), "デーモンブリッジを利用できません")
                        .to_owned(),
                },
            );
        }
    }

    pub fn set_plugin_tab(&mut self, tab: PluginTab) {
        self.plugin_tab = tab;
        self.plugin_tab_chosen = true;
        if tab == PluginTab::Discover {
            self.plugin_page = false;
        }
        self.sync_settings_screen();
        self.pending_plugin_removal = None;
    }

    pub fn matches_plugin_search(&self, fields: &[&str]) -> bool {
        let query = self.plugin_search.text.trim().to_lowercase();
        query.is_empty()
            || fields
                .iter()
                .any(|field| field.to_lowercase().contains(&query))
    }

    /// The decision in effect, or `None` while unreviewed or bypassed (upstream
    /// `getEffectiveDecision`).
    pub fn plugin_approval(&self, plugin_id: &str) -> Option<bool> {
        if self.prefs.plugin_approval_bypass() {
            return None;
        }
        self.prefs.plugin_approval(host_id(self)?, plugin_id)
    }

    /// Whether the plugin's client code may run (upstream `isApproved`).
    pub fn plugin_allowed(&self, plugin_id: &str) -> bool {
        self.prefs.plugin_approval_bypass() || self.plugin_approval(plugin_id) == Some(true)
    }

    /// Compatibility errors show before approval; the plugin has not run any code.
    fn plugin_snapshot_visible(&self, plugin: &PluginRuntimeSnapshot) -> bool {
        self.plugin_allowed(&plugin.plugin_id)
            || plugin
                .error
                .as_deref()
                .is_some_and(crate::plugin_panel::is_app_requirement_error)
    }

    pub fn set_plugin_approval_bypass(&mut self, enabled: bool) {
        self.prefs.set_plugin_approval_bypass(enabled);
        self.reconcile_plugin_approvals();
        self.sync_plugin_approvals();
    }

    /// The prompt currently at the front of the approval queue, or `None` when idle.
    pub fn plugin_approval_request(&self) -> Option<&PluginApprovalRequest> {
        self.plugin_approval_queue.first()
    }

    /// The 1-based step and batch total while more than one prompt waits, matching upstream's
    /// `PluginExecutionApprovalQueueState`.
    pub fn plugin_approval_progress(&self) -> Option<(usize, usize)> {
        let total = self.plugin_approval_completed + self.plugin_approval_queue.len();
        (!self.plugin_approval_queue.is_empty() && total > 1)
            .then(|| (self.plugin_approval_completed + 1, total))
    }

    /// Aligns queued prompts with the host's current compatible client plugins (upstream
    /// `reconcileHostPlugins`). Unreviewed plugins are enqueued in list order; plugins no longer
    /// present are pruned without recording a decision.
    pub(crate) fn reconcile_plugin_approvals(&mut self) {
        let Some(server_id) = host_id(self).map(str::to_owned) else {
            self.clear_plugin_approval_pending();
            return;
        };
        if self.prefs.plugin_approval_bypass() {
            self.clear_plugin_approval_pending();
            return;
        }
        let promptable: Vec<String> = self
            .plugins
            .iter()
            .filter(|plugin| self.client_plugins.contains(&plugin.id))
            .map(|plugin| plugin.id.clone())
            .collect();
        let active: BTreeSet<&str> = promptable.iter().map(String::as_str).collect();
        self.plugin_approval_queue
            .retain(|item| item.server_id != server_id || active.contains(item.plugin_id.as_str()));
        if self.plugin_approval_queue.is_empty() {
            self.plugin_approval_completed = 0;
        }
        for plugin_id in promptable {
            if self.prefs.plugin_approval(&server_id, &plugin_id).is_some() {
                continue;
            }
            if self
                .plugin_approval_queue
                .iter()
                .any(|item| item.server_id == server_id && item.plugin_id == plugin_id)
            {
                continue;
            }
            let id = self.plugin_approval_next_id;
            self.plugin_approval_next_id += 1;
            self.plugin_approval_queue.push(PluginApprovalRequest {
                id,
                server_id: server_id.clone(),
                plugin_id,
            });
        }
    }

    /// Answers the active prompt with `request_id`; answers for any other ID are ignored
    /// (upstream `PluginExecutionApprovals.answer`).
    pub fn answer_plugin_approval(&mut self, request_id: u64, allowed: bool) {
        let Some(current) = self.plugin_approval_queue.first().cloned() else {
            return;
        };
        if current.id != request_id {
            return;
        }
        self.plugin_approval_queue.remove(0);
        if self.plugin_approval_queue.is_empty() {
            self.plugin_approval_completed = 0;
        } else {
            self.plugin_approval_completed += 1;
        }
        if host_id(self) == Some(current.server_id.as_str()) {
            self.update_plugin_approval(&current.plugin_id, Some(allowed));
        } else {
            self.prefs
                .set_plugin_approval(&current.server_id, &current.plugin_id, Some(allowed));
        }
    }

    /// Declines every remaining queued prompt and empties the queue (upstream `dismissQueue`).
    pub fn dismiss_plugin_approvals(&mut self) {
        if self.plugin_approval_queue.is_empty() {
            return;
        }
        let remaining = std::mem::take(&mut self.plugin_approval_queue);
        self.plugin_approval_completed = 0;
        let current_host = host_id(self).map(str::to_owned);
        let mut touched_current = false;
        for item in remaining {
            self.prefs
                .set_plugin_approval(&item.server_id, &item.plugin_id, Some(false));
            if current_host.as_deref() == Some(item.server_id.as_str()) {
                touched_current = true;
            }
        }
        if touched_current {
            self.sync_plugin_approvals();
        }
    }

    pub(crate) fn sync_explorer_page(&mut self) {
        let workspace = self.page == Page::Workspace;
        if self.explorer_on_workspace_page != workspace {
            self.explorer_on_workspace_page = workspace;
            self.sync_changes();
            if self.explorer_open {
                self.notify_plugin_workspace();
            }
        }
    }

    fn sync_plugin_approvals(&mut self) {
        let Some(server_id) = host_id(self).map(str::to_owned) else {
            return;
        };
        let bypass = self.prefs.plugin_approval_bypass();
        let approved = self.prefs.approved_plugin_ids(&server_id);
        let allowed = |id: &String| bypass || approved.contains(id);
        // A revoked plugin must also lose its open panels, including in inactive workspaces.
        self.plugin_runtime_details.retain(|id, _| allowed(id));
        self.plugin_surfaces
            .retain(|panel| allowed(&panel.plugin_id));
        let mut snapshots = std::mem::take(&mut self.plugin_runtime_snapshots);
        snapshots.retain(|plugin| self.plugin_snapshot_visible(plugin));
        self.plugin_runtime_snapshots = snapshots;
        self.publish_unsaved();
        self.sync_settings_screen();
        for tabs in self.explorer_agent_tabs.values_mut() {
            tabs.retain(|(id, _)| allowed(id));
        }
        let had_plugin = self.explorer_panels.contains_key(&self.selected_workspace);
        self.explorer_panels.retain(|_, (id, _)| allowed(id));
        if had_plugin && !self.explorer_panels.contains_key(&self.selected_workspace) {
            self.ensure_explorer_root();
        }
        let mut changed = false;
        let mut removed_panes = Vec::new();
        for (workspace, layout) in self.workspace_tabs.iter_mut() {
            for pane in layout.update_panes(|pane| {
                let previous = pane.slots.len();
                pane.slots.retain(|tab| {
                    !matches!(tab,
                        WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel {plugin_id, ..})
                        if !allowed(plugin_id)
                    )
                });
                changed |= previous != pane.slots.len();
            }) {
                removed_panes.push((workspace.clone(), pane));
            }
        }
        for (workspace, pane) in removed_panes {
            self.forget_pane_toolbar_density(&workspace, pane);
        }
        if changed {
            self.layout.dirty = true;
            self.restore_workspace_tab();
            self.sync_composer_owner();
        }
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::SetPluginApprovals {
                server_id,
                allowed: approved,
                bypass,
            });
        }
    }

    pub fn set_plugin_approval(&mut self, plugin_id: &str, allowed: bool) {
        self.update_plugin_approval(plugin_id, Some(allowed));
    }

    fn update_plugin_approval(&mut self, plugin_id: &str, decision: Option<bool>) {
        let Some(server_id) = host_id(self).map(str::to_owned) else {
            return;
        };
        self.prefs
            .set_plugin_approval(&server_id, plugin_id, decision);
        self.plugin_approval_queue
            .retain(|item| !(item.server_id == server_id && item.plugin_id == plugin_id));
        if self.plugin_approval_queue.is_empty() {
            self.plugin_approval_completed = 0;
        }
        self.sync_plugin_approvals();
    }

    fn send_gallery_mutation(&mut self, command: BridgeCommand) {
        if self.plugin_busy {
            return;
        }
        if self.is_connected()
            && self
                .bridge_commands
                .as_ref()
                .is_some_and(|commands| commands.send(command).is_ok())
        {
            self.plugin_busy = true;
            self.plugin_error = None;
        } else {
            self.plugin_error = Some(
                tr(
                    self.settings.lang(),
                    "デスクトップアプリがデーモンに接続されていません",
                )
                .into(),
            );
        }
    }

    pub fn set_plugins_enabled(&mut self, enabled: bool) {
        if self.managed_host.is_some() {
            self.request_remote_settings(Some(enabled));
        } else {
            self.send_gallery_mutation(BridgeCommand::SetPluginsEnabled { enabled });
        }
    }

    pub fn confirm_plugin_removal(&mut self) {
        if let Some(plugin_id) = self.pending_plugin_removal.take() {
            self.send_gallery_mutation(BridgeCommand::RemovePlugin { plugin_id });
        }
    }

    pub fn install_plugin(&mut self, source: String) {
        self.queue_plugin_install(crate::bridge::PluginInstallSource::Registry(source));
    }

    fn queue_plugin_install(&mut self, source: crate::bridge::PluginInstallSource) {
        self.send_gallery_mutation(BridgeCommand::InstallPlugin {
            source,
            enable_first: self.plugins_enabled == Some(false),
        });
    }

    pub(crate) fn install_plugin_from_folder(&mut self) {
        if !self.live_mode || self.plugin_busy || rune::is_headless() {
            return;
        }
        let title = tr(self.settings.lang(), "フォルダからインストール");
        crate::file_dialog::open(
            self,
            move || rfd::FileDialog::new().set_title(title).pick_folder(),
            |state, folder| state.install_plugin_from_folder_with(|| Some(folder)),
        );
    }

    /// Inject the chooser so headless tests can exercise the same path validation and install.
    pub fn install_plugin_from_folder_with(
        &mut self,
        pick: impl FnOnce() -> Option<std::path::PathBuf>,
    ) {
        let Some(path) = pick() else { return };
        if let Some(source) = path.to_str().filter(|_| path.is_absolute()) {
            self.queue_plugin_install(crate::bridge::PluginInstallSource::Directory(
                source.to_owned(),
            ));
        } else {
            self.plugin_error = Some(
                tr(
                    self.settings.lang(),
                    "有効な UTF-8 の絶対パスでフォルダを指定してください。",
                )
                .into(),
            );
        }
    }

    pub(crate) fn apply_plugin_gallery(&mut self, update: PluginGalleryUpdate) {
        use PluginGalleryUpdate::*;
        match update {
            Config(enabled) => self.plugins_enabled = enabled,
            Registry(entries) => self.plugin_registry = entries,
            Categories(categories) => self.plugin_categories = categories,
            Descriptions(descriptions) => self.plugin_descriptions = descriptions,
            Clients(clients) => {
                self.client_plugins = clients;
                self.reconcile_plugin_approvals();
            }
            RuntimeDetails(id, pending) => {
                if let Some(details) = pending.take(&id)
                    && (host_id(self).is_none() || self.plugin_allowed(&id))
                {
                    self.plugin_runtime_details.insert(id, details);
                }
            }
            Enabled(enabled) => {
                self.plugins_enabled = Some(enabled);
                self.plugin_busy = false;
            }
            Installed => self.plugin_busy = false,
            Removed(id) => {
                self.plugin_busy = false;
                self.update_plugin_approval(&id, None);
                let mut plugins = std::mem::take(&mut self.plugins);
                plugins.retain(|plugin| plugin.id != id);
                self.replace_live_plugins(plugins);
            }
            Failed(message) => {
                self.plugin_busy = false;
                self.plugin_error = Some(message);
            }
            LoadFailed(message) => self.plugin_error = Some(message),
        }
        self.sync_settings_screen();
    }

    /// Replaces the live plugin settings projection, preserves compatible per-plugin UI state,
    /// and starts the initial log read for the implicitly selected plugin.
    pub(crate) fn replace_live_plugins(&mut self, plugins: Vec<PluginInstallation>) {
        if !self.live_mode {
            return;
        }
        // Like the upstream gallery, choose once. Installing from Discover keeps that tab open.
        if !self.plugin_tab_chosen {
            self.set_plugin_tab(if plugins.is_empty() {
                PluginTab::Discover
            } else {
                PluginTab::Installed
            });
        }
        self.plugins = plugins;
        self.plugins_listed = true;
        let selection_valid = self
            .plugins
            .iter()
            .any(|plugin| plugin.id == self.selected_plugin);
        let selection_changed = if selection_valid {
            false
        } else {
            let next = self
                .plugins
                .first()
                .map(|plugin| plugin.id.clone())
                .unwrap_or_default();
            let changed = next != self.selected_plugin;
            self.selected_plugin = next;
            changed
        };
        if self.open_listing().is_none() && !selection_valid {
            self.plugin_page = false;
        }
        let plugin_ids = self
            .plugins
            .iter()
            .map(|plugin| plugin.id.clone())
            .collect::<BTreeSet<_>>();
        if let Some(server_id) = host_id(self).map(str::to_owned) {
            if self.prefs.prune_plugin_approvals(&server_id, &plugin_ids) {
                self.sync_plugin_approvals();
            }
            self.plugin_approval_queue
                .retain(|item| item.server_id != server_id || plugin_ids.contains(&item.plugin_id));
            if self.plugin_approval_queue.is_empty() {
                self.plugin_approval_completed = 0;
            }
        }
        crate::plugin_themes::reconcile(self, true);
        self.reconcile_plugin_approvals();
        if self
            .pending_plugin_removal
            .as_ref()
            .is_some_and(|id| !plugin_ids.contains(id))
        {
            self.pending_plugin_removal = None;
        }
        self.plugin_actions
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));
        self.plugin_logs
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));
        self.plugin_log_states
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));
        self.plugin_updates
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));

        let installed = self
            .open_listing()
            .and_then(|listing| self.listing_plugin(listing))
            .map(|plugin| plugin.id.clone());
        if let Some(plugin_id) = installed {
            let tab = self.plugin_page_tab;
            select_plugin(self, &plugin_id);
            self.plugin_page_tab = tab;
        }
        self.sync_settings_screen();
        if self.plugin_page {
            self.request_plugin_registry_detail();
        }
        if !self.selected_plugin.is_empty()
            && (selection_changed
                || (!self.plugin_logs.contains_key(&self.selected_plugin)
                    && !self.plugin_log_states.contains_key(&self.selected_plugin)))
        {
            let plugin_id = self.selected_plugin.clone();
            self.request_plugin_logs(&plugin_id);
        }
    }

    /// The installed plugin that came from a registry listing.
    pub(crate) fn listing_plugin(&self, listing: &str) -> Option<&PluginInstallation> {
        self.plugins
            .iter()
            .find(|plugin| plugin.registry_id.as_deref() == Some(listing))
    }

    pub(crate) fn request_plugin_registry_detail(&mut self) {
        if !self.live_mode || !self.is_connected() || self.managed_host.is_some() {
            return;
        }
        let listing = match self.open_listing() {
            Some(listing) => Some(listing.to_owned()),
            None => self
                .plugins
                .iter()
                .find(|plugin| plugin.id == self.selected_plugin)
                .and_then(|plugin| plugin.registry_id.clone()),
        };
        let Some(id) = listing else {
            return;
        };
        if self.plugin_registry_details.contains_key(&id)
            || self.plugin_registry_detail_pending.contains(&id)
        {
            return;
        }
        if let Some(commands) = &self.bridge_commands
            && commands
                .send(BridgeCommand::FetchPluginRegistryDetail { id: id.clone() })
                .is_ok()
        {
            self.plugin_registry_detail_pending.insert(id);
        }
    }

    pub fn select_plugin_page_tab(&mut self, tab: PluginPageTab) {
        self.plugin_page_tab = tab;
        self.request_plugin_registry_detail();
    }

    pub(crate) fn request_plugin_update_preview(&mut self) {
        if !self.live_mode
            || !self.is_connected()
            || self.managed_host.is_some()
            || self.plugin_update_preview_pending
        {
            return;
        }
        if let Some(commands) = &self.bridge_commands
            && commands.send(BridgeCommand::PreviewPluginUpdates).is_ok()
        {
            self.plugin_update_preview_pending = true;
            self.plugin_update_preview_error = None;
        }
    }

    pub(crate) fn apply_plugin_updates(&mut self, proposals: Vec<serde_json::Value>) {
        if !self.live_mode || self.managed_host.is_some() || proposals.is_empty() {
            return;
        }
        if let Some(commands) = &self.bridge_commands
            && commands
                .send(BridgeCommand::ApplyPluginUpdates { proposals })
                .is_ok()
        {
            self.plugin_update_pending = true;
            self.plugin_error = None;
        }
    }

    /// Replaces the owned live plugin panel/runtime projection. Runtime data is already UI-safe
    /// when it arrives here; this method performs no plugin or daemon work.
    /// Sends the current local text for an input when no earlier change event is still waiting.
    /// Events sent while the plugin tree is still catching up would otherwise carry a stale
    /// handler/revision and drop keystrokes.
    pub(crate) fn send_plugin_text_input(&mut self, input_key: &str) {
        let Some(entry) = self.plugin_text_inputs.get(input_key) else {
            return;
        };
        if !entry.pending_edit || entry.in_flight.is_some() || entry.edit.text == entry.plugin_value
        {
            return;
        }
        let Some(target) = entry.target.clone() else {
            return;
        };
        let text = entry.edit.text.clone();
        let sent = dispatch_plugin_ui_event_with_payload(
            self,
            &target.plugin_id,
            &target.panel_id,
            target.revision,
            target.handler_id,
            Some(serde_json::Value::String(text)),
        );
        if sent && let Some(entry) = self.plugin_text_inputs.get_mut(input_key) {
            entry.in_flight = Some(target);
        }
    }

    /// Delivers the latest local text once the plugin echoes an earlier change or sends a new
    /// tree revision for the field's panel.
    fn flush_pending_plugin_text_inputs(&mut self) {
        let keys: Vec<String> = self.plugin_text_inputs.keys().cloned().collect();
        for key in keys {
            self.send_plugin_text_input(&key);
        }
    }

    pub(crate) fn replace_plugin_runtime_snapshots(
        &mut self,
        snapshots: Vec<PluginRuntimeSnapshot>,
    ) {
        if self.live_mode {
            // A snapshot queued before a denial must not bring back a panel or pill.
            let mut snapshots = snapshots;
            if host_id(self).is_some() {
                snapshots.retain(|plugin| self.plugin_snapshot_visible(plugin));
            }
            let previous = self.explorer_tab();
            self.plugin_runtime_details
                .retain(|id, _| snapshots.iter().any(|plugin| &plugin.plugin_id == id));
            // Settings lists all non-settings panels. Keep navigation surfaces separate.
            self.plugin_surfaces.clear();
            for plugin in &mut snapshots {
                self.plugin_surfaces
                    .extend(plugin.panels.extract_if(.., |panel| {
                        panel.location == "screen"
                            || crate::plugin_panel::is_sidebar(&panel.location)
                    }));
            }
            self.plugin_runtime_snapshots = snapshots;
            crate::plugin_themes::reconcile(self, false);
            self.reconcile_plugin_pill();
            self.reconcile_file_panels();
            self.publish_unsaved();
            crate::plugin_view::sync_plugin_text_inputs(
                &self.plugin_runtime_snapshots,
                &self.plugin_surfaces,
                &mut self.plugin_text_inputs,
            );
            self.flush_pending_plugin_text_inputs();
            self.sync_settings_screen();
            self.retain_selected_workspace_plugin_panels();
            if self.explorer_open && previous != self.explorer_tab() {
                self.ensure_explorer_root();
                self.notify_plugin_workspace();
            }
        }
    }

    /// Drops plugin panels rendered for a workspace other than the current selection, so a
    /// queued or stale snapshot can never show (or accept presses on) another workspace's tree.
    fn retain_selected_workspace_plugin_panels(&mut self) {
        let selected = self.selected_workspace.as_str();
        for plugin in &mut self.plugin_runtime_snapshots {
            plugin.panels.retain(|panel| {
                panel.location == "settings"
                    || (matches!(panel.location.as_str(), "workspace" | "explorer")
                        && panel.workspace_id == selected)
            });
        }
    }

    /// Marks unacknowledged plugin mutations and log reads as failed when the daemon connection
    /// drops. The refreshed list remains authoritative for the plugin's actual enablement state.
    pub(crate) fn fail_in_flight_plugin_requests(&mut self, message: &str) {
        self.pending_plugin_removal = None;
        if self.plugin_busy {
            self.plugin_busy = false;
            self.plugin_error = Some(message.to_owned());
        }
        for action in self.plugin_actions.values_mut() {
            if action.in_flight() {
                action.status = PluginActionStatus::Failed {
                    code: None,
                    message: message.to_owned(),
                };
            }
        }
        for log_state in self.plugin_log_states.values_mut() {
            if matches!(&*log_state, PluginLogRequestState::Loading) {
                *log_state = PluginLogRequestState::Failed {
                    code: None,
                    message: message.to_owned(),
                };
            }
        }
    }

    /// Records the terminal result of one live plugin mutation.
    pub(crate) fn finish_plugin_action(
        &mut self,
        plugin_id: &str,
        action: PluginActionKind,
        outcome: PluginActionOutcome,
    ) {
        let status = match outcome {
            PluginActionOutcome::Succeeded => PluginActionStatus::Succeeded,
            PluginActionOutcome::Failed { code, message } => {
                PluginActionStatus::Failed { code, message }
            }
        };
        self.plugin_actions
            .insert(plugin_id.to_owned(), PluginActionState { action, status });
    }

    /// Stores a bounded live log tail for one plugin.
    pub(crate) fn replace_plugin_logs(
        &mut self,
        plugin_id: &str,
        mut entries: Vec<PluginLogEntry>,
    ) {
        if entries.len() > MAX_PLUGIN_LOG_ENTRIES {
            let overflow = entries.len() - MAX_PLUGIN_LOG_ENTRIES;
            entries = entries.split_off(overflow);
        }
        self.plugin_log_states.remove(plugin_id);
        self.plugin_logs.insert(plugin_id.to_owned(), entries);
    }

    /// Records why a live plugin-log read failed without exposing more than the daemon error.
    pub(crate) fn fail_plugin_logs(
        &mut self,
        plugin_id: &str,
        code: Option<String>,
        message: String,
    ) {
        self.plugin_log_states.insert(
            plugin_id.to_owned(),
            PluginLogRequestState::Failed { code, message },
        );
    }

    pub(crate) fn finish_tab_archive(&mut self, id: &str, error: Option<String>) {
        let Some((ws, pane_id, index)) = self.pending_archives.remove(id) else {
            return;
        };
        if let Some(message) = error {
            crate::sidebar_archive::toast(self, message);
            if let Some(layout) = self.workspace_tabs.get_mut(&ws) {
                let dest = if layout.root.pane(pane_id).is_some() {
                    pane_id
                } else {
                    layout.focused_pane_id
                };
                let focused = dest == layout.focused_pane_id;
                let pane = layout.pane_mut(dest).unwrap();
                let tabs = &mut pane.slots;
                tabs.insert(
                    index.min(tabs.len()),
                    WorkspaceTabSlot::Agent(id.to_owned()),
                );
                pane.repair_selection();
                if focused && self.selected_workspace == ws && self.selected_agent.is_empty() {
                    self.selected_agent = id.to_owned();
                    self.sync_composer_owner();
                    self.notify_selected_agent();
                }
            }
        } else {
            for workspace in &mut self.workspaces {
                workspace.agents.retain(|agent| agent.id != id);
            }
            if self.live_mode {
                self.archived_until_removed.insert(id.to_owned());
            }
        }
        self.layout.dirty = true;
    }

    pub(crate) fn fail_tab_archives(&mut self, reason: &str) {
        let mut pending: Vec<_> = self
            .pending_archives
            .iter()
            .map(|(id, (_, _, index))| (*index, id.clone()))
            .collect();
        pending.sort();
        for (_, id) in pending {
            self.finish_tab_archive(&id, Some(reason.to_owned()));
        }
    }

    /// Replaces the live directory projection while retaining already-received timeline rows for
    /// agents that survive the replacement. Returns whether the selected agent changed.
    pub(crate) fn replace_live_workspaces(&mut self, mut workspaces: Vec<Workspace>) -> bool {
        self.archived_until_removed.retain(|id| {
            workspaces
                .iter()
                .flat_map(|ws| &ws.agents)
                .any(|a| a.id == *id)
        });
        // Move paging state only along with the rows it describes.
        let mut previous_pages = std::mem::take(&mut self.timeline_pages);
        for workspace in &mut workspaces {
            workspace
                .agents
                .retain(|a| !self.archived_until_removed.contains(&a.id));
            let Some(existing_workspace) = self
                .workspaces
                .iter()
                .find(|existing| existing.id == workspace.id)
            else {
                continue;
            };
            // The subscription can observe removal before the RPC reply.
            if !self.pending_archives.is_empty() {
                for agent in &existing_workspace.agents {
                    if self.pending_archives.contains_key(&agent.id)
                        && !workspace.agents.iter().any(|a| a.id == agent.id)
                    {
                        workspace.agents.push(agent.clone());
                    }
                }
            }
            for agent in &mut workspace.agents {
                if let Some(existing_agent) = existing_workspace
                    .agents
                    .iter()
                    .find(|existing| existing.id == agent.id)
                {
                    agent.timeline = existing_agent.timeline.clone();
                    if let Some((id, page)) = previous_pages.remove_entry(&agent.id) {
                        self.timeline_pages.insert(id, page);
                    }
                }
            }
        }

        let pending = |(agent_id, request_id): &PermissionKey| {
            workspaces.iter().flat_map(|ws| &ws.agents).any(|agent| {
                agent.id == *agent_id
                    && agent
                        .pending_permissions
                        .iter()
                        .any(|p| p.id == *request_id)
            })
        };
        self.permission_responses.retain(pending);
        self.permission_drafts.retain(|key, _| pending(key));
        let retained = |id: &String| {
            workspaces.iter().any(|w| {
                &w.id == id
                    && self
                        .workspaces
                        .iter()
                        .any(|old| old.id == w.id && old.path == w.path)
            })
        };
        self.explorers.retain(|id, model| {
            if retained(id) {
                return true;
            }
            model.stop_changes(id, self.bridge_commands.as_ref());
            false
        });
        self.files.retain(|(id, _), file| {
            if retained(id) {
                return true;
            }
            file.close(self.bridge_commands.as_ref());
            false
        });
        self.explorer_agent_tabs.retain(|id, _| retained(id));
        self.explorer_panels.retain(|id, _| retained(id));
        self.publish_unsaved();
        self.compose.cancelling.retain(|id| {
            workspaces
                .iter()
                .flat_map(|workspace| &workspace.agents)
                .any(|agent| agent.id == *id && agent.status.can_interrupt())
        });
        self.workspaces = workspaces;
        self.directory_loaded = true;
        let saved = self.saved_directory.take();
        if self.projects_loaded {
            self.sync_sidebar_order();
        }
        self.reconcile_workspace_tabs();
        let previous_workspace = self.selected_workspace.clone();
        let restoring = self.restore_layout(saved.map(|saved| saved.workspaces));
        self.ensure_file_tabs();
        if let Some(target) = &self.initial_project
            && let Some(id) = target
                .workspace_id
                .as_ref()
                .filter(|id| {
                    self.workspaces.iter().any(|workspace| {
                        workspace.id == **id
                            && crate::sidebar_model::project_key(workspace) == target.project_id
                    })
                })
                .cloned()
                .or_else(|| {
                    crate::sidebar_layout::first_project_workspace(self, &target.project_id)
                })
        {
            self.selected_workspace = id;
            self.initial_project = None;
        }
        // The form stays until its agent is created, and then until the new workspace is listed.
        let form = self.standalone_form()
            || self.selected_workspace.is_empty() && self.compose.pending_selection.is_some();
        let selection_valid = form
            || !restoring
                && self
                    .selected_workspace_tabs()
                    .iter()
                    .any(|s| s.listed_agent() == Some(self.selected_agent.as_str()));
        if !selection_valid {
            if let Some(workspace) = self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == self.selected_workspace)
                .or_else(|| {
                    // Don't show an unrelated agent while the project is empty.
                    if self.initial_project.is_some() {
                        None
                    } else {
                        self.visible_workspaces().next()
                    }
                })
            {
                self.selected_workspace = workspace.id.clone();
                self.selected_agent = self.first_workspace_agent(&self.selected_workspace);
            } else {
                self.selected_workspace.clear();
                self.selected_agent.clear();
            }
        }
        if self.selected_workspace != previous_workspace
            || !form && (restoring || self.selected_workspace().is_none())
        {
            // Another workspace's tab with the same identity must not become active, and a
            // menu of the workspace that went away must not reopen with the next one.
            self.pending_timeline_link = None;
            self.link_menu = None;
            self.active_tab = ActiveTab::Agent;
            self.compose.pending_selection = None;
            self.open_menu = None;
            self.tab_actions = Default::default();
            self.restore_workspace_tab();
            self.visit_workspace();
        }
        self.normalize_active_tab();
        self.sync_composer_owner();
        self.retain_selected_workspace_plugin_panels();
        if previous_workspace != self.selected_workspace
            || !self.explorers.contains_key(&self.selected_workspace)
        {
            self.ensure_explorer_root();
        }
        !selection_valid
            && self.compose.pending_selection.is_none()
            && !self.selected_agent.is_empty()
    }

    /// The timeline of agent `agent_id`, wherever it is listed.
    fn agent_timeline_mut(&mut self, agent_id: &str) -> Option<&mut Vec<TimelineEntry>> {
        self.workspaces
            .iter_mut()
            .flat_map(|workspace| workspace.agents.iter_mut())
            .find(|agent| agent.id == agent_id)
            .map(|agent| &mut agent.timeline)
    }

    /// Opens a view of an agent on another host, keeping the local workspace selection and
    /// timeline caches untouched. The composer draft of the view being replaced is kept for its
    /// own `(server_id, agent_id)` and the target's draft is restored (#526).
    pub(crate) fn open_remote_agent(&mut self, server_id: &str, agent_id: &str) {
        self.release_chat();
        // Reopening the same agent keeps its shown view, loaded rows and live subscription
        // instead of rebuilding it as `live: false` while the watch task is reused (#584).
        if self
            .remote_agent
            .as_ref()
            .is_some_and(|view| view.server_id == server_id && view.agent_id == agent_id)
        {
            self.sync_composer_owner();
            return;
        }
        let host_label = self
            .connected_hosts
            .iter()
            .find(|host| host.server_id.as_option().is_some_and(|id| id == server_id))
            .and_then(|host| host.label.as_option().cloned())
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| server_id.to_owned());
        let mut session = AgentSession {
            id: agent_id.to_owned(),
            title: agent_id.to_owned(),
            ..Default::default()
        };
        if let Some((title, provider)) = self
            .schedules
            .hosts
            .get(server_id)
            .and_then(|host| host.agents.as_ref()?.get(agent_id))
        {
            session.title = title.clone();
            session.provider = crate::bridge::provider_label(provider);
        } else if let Some(PeerLookup::Resolved(Some(row))) = self
            .peer_senders
            .borrow()
            .get(&(server_id.to_owned(), agent_id.to_owned()))
        {
            session.title = row.title.clone();
            session.provider = row.provider.clone();
            session.config.cwd = row.cwd.clone();
        }
        self.remote_agent = Some(RemoteAgentView {
            server_id: server_id.to_owned(),
            agent_id: agent_id.to_owned(),
            workspace_id: None,
            host_label,
            request_id: 0,
            loading: false,
            pending_before: None,
            error: None,
            session,
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            retention: Default::default(),
            epoch: None,
            retirements: BTreeMap::new(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: PendingPermissions::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            pending_rewind: None,
            sending: false,
            send_request_id: 0,
            send_error: None,
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
        });
        self.remote_agent_refresh_pending = false;
        self.sync_composer_owner();
        self.send_watch_remote_agent(server_id, agent_id);
        self.request_remote_agent(None);
    }

    pub(crate) fn close_remote_agent(&mut self) {
        if self.remote_agent.take().is_some() {
            self.pending_timeline_link = None;
            self.link_menu = None;
            self.send_unwatch_remote_agent();
            self.remote_agent_refresh_pending = false;
            self.sync_composer_owner();
        }
    }

    fn send_watch_remote_agent(&self, server_id: &str, agent_id: &str) {
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::WatchRemoteAgent {
                server_id: server_id.to_owned(),
                agent_id: agent_id.to_owned(),
            });
        }
    }

    fn send_unwatch_remote_agent(&self) {
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::UnwatchRemoteAgent);
        }
    }

    /// Re-requests the live subscription for the displayed remote agent after reconnecting.
    pub(crate) fn resume_remote_agent_live(&mut self) {
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        let (server_id, agent_id) = (view.server_id.clone(), view.agent_id.clone());
        if self.live_mode && self.is_connected() {
            self.send_watch_remote_agent(&server_id, &agent_id);
        }
    }

    /// The bridge connection dropped, ending any live subscription it held.
    pub(crate) fn remote_agent_disconnected(&mut self) {
        if let Some(view) = self.remote_agent.as_mut() {
            view.live = false;
        }
        self.fail_remote_rewind();
    }

    /// Sends the remote view's input to the displayed agent on its host. The input stays in
    /// place until the host accepts it; a failure keeps it for a retry and shows the error.
    #[cfg(test)]
    pub(crate) fn send_remote_message(&mut self) {
        self.send_remote_message_action(false);
    }

    /// Sends the remote view's input using the same active-turn behavior decision as a local
    /// composer send; a queued send clears the composer and shows its optimistic queue row.
    pub(crate) fn send_remote_message_action(&mut self, alternate: bool) {
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        if view.sending {
            return;
        }
        let mut behavior = crate::composer::send_behavior_for_host(
            self,
            Some(&view.server_id),
            &view.session,
            &view.pending_permissions,
            alternate,
        );
        let running = view.session.status.can_interrupt();
        let (server_id, agent_id) = (view.server_id.clone(), view.agent_id.clone());
        let composer_key = ComposerDraftKey::remote(&server_id, &agent_id);
        let raw_text = self.composer_text(&composer_key).to_owned();
        let text = raw_text.trim().to_owned();
        let attachments = self
            .compose
            .attachments
            .get(&composer_key)
            .cloned()
            .unwrap_or_default();
        let attachment_ids: Vec<u64> = attachments.iter().map(|item| item.id).collect();
        let (images, ready) = composer::outgoing_attachments(&attachments);
        if text.is_empty() && images.is_empty() && ready.is_empty() {
            return;
        }
        let disconnected = tr(self.settings.lang(), "ホストが接続されていません").to_owned();
        if !self.is_connected() {
            if let Some(view) = self.remote_agent.as_mut() {
                view.send_error = Some(disconnected);
            }
            return;
        }
        let switch = composer::provider_switch::outgoing(self, &composer_key).map(Box::new);
        // A provider switch never cuts into the running turn.
        if switch.is_some() && running && self.supports_agent_message_queue_for(Some(&server_id)) {
            behavior = crate::composer::SendBehavior::Queue;
        }
        let queued = behavior == crate::composer::SendBehavior::Queue;
        let owner_key = composer_key.queue_key();
        self.next_remote_request = self.next_remote_request.wrapping_add(1);
        let request_id = self.next_remote_request;
        let key = (server_id.clone(), agent_id.clone());
        let message_id = match self.remote_resends.get(&key) {
            Some(resend)
                if resend.text == text
                    && resend.attachments == attachment_ids
                    && resend.switch == switch =>
            {
                resend.message_id.clone()
            }
            _ => composer::client_message_id(),
        };
        self.remote_resends.insert(
            key.clone(),
            RemoteResend {
                text: text.clone(),
                attachments: attachment_ids.clone(),
                switch: switch.clone(),
                message_id: message_id.clone(),
            },
        );
        if queued {
            self.queues.entry(owner_key.clone()).or_default().enqueue(
                &message_id,
                &text,
                &images,
                &ready,
                switch.as_deref(),
            );
        }
        let switches = switch.is_some();
        let sent = self.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(crate::bridge::BridgeCommand::SendRemoteMessage {
                    server_id,
                    agent_id,
                    text: text.clone(),
                    request_id,
                    message_id: message_id.clone(),
                    images,
                    attachments: ready,
                    switch,
                    behavior,
                })
                .is_ok()
        });
        let mut queued_attachments = Vec::new();
        if sent {
            if queued {
                queued_attachments = self
                    .compose
                    .attachments
                    .remove(&composer_key)
                    .unwrap_or_default();
                self.clear_composer_draft(&composer_key);
                self.compose.notices.remove(&owner_key);
            }
            if switches {
                composer::provider_switch::dispatched(self, &composer_key);
            }
            self.remote_sends.insert(
                key,
                RemoteSend {
                    request_id,
                    message_id,
                    text: text.clone(),
                    raw_text,
                    attachments: attachment_ids,
                    switches,
                    queued,
                    queued_attachments,
                },
            );
        } else if queued && let Some(queue) = self.queues.get_mut(&owner_key) {
            queue.rollback_enqueue(&message_id);
        }
        let Some(view) = self.remote_agent.as_mut() else {
            return;
        };
        if sent {
            view.send_request_id = request_id;
            view.sending = true;
            view.send_error = None;
        } else {
            view.send_error = Some(disconnected);
        }
    }

    /// Applies a remote message send, ignoring replies for a superseded send or another view.
    /// The sent agent's stored draft and message id are cleared even when its view is no
    /// longer shown (#544).
    pub(crate) fn apply_remote_message_sent(
        &mut self,
        server_id: String,
        agent_id: String,
        request_id: u64,
        result: Result<(), String>,
    ) {
        let key = (server_id.clone(), agent_id.clone());
        let Some(pending) = self.remote_sends.get(&key) else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        let sent = self
            .remote_sends
            .remove(&key)
            .expect("the pending send was found");
        let showing = self
            .remote_agent
            .as_ref()
            .is_some_and(|view| view.server_id == server_id && view.agent_id == agent_id);
        let composer_key = ComposerDraftKey::remote(&server_id, &agent_id);
        match result {
            Ok(()) => {
                // Only an accepted send clears the message id.
                self.remote_resends.remove(&key);
                if sent.switches {
                    composer::provider_switch::delivered(self, &composer_key, sent.queued);
                }
                if sent.queued {
                    // A queued send already cleared the composer; newer input stays. Its sent
                    // attachments are gone from the composer too, so drop their thumbnails (#585).
                    for attachment in &sent.queued_attachments {
                        self.compose.thumbnails.remove(&attachment.id);
                    }
                    if showing {
                        if let Some(view) = self.remote_agent.as_mut()
                            && view.send_request_id == request_id
                        {
                            view.sending = false;
                            view.send_error = None;
                        }
                        self.refresh_remote_agent();
                    }
                    return;
                }
                let empty =
                    if let Some(attachments) = self.compose.attachments.get_mut(&composer_key) {
                        attachments.retain(|item| !sent.attachments.contains(&item.id));
                        attachments.is_empty()
                    } else {
                        false
                    };
                if empty {
                    self.compose.attachments.remove(&composer_key);
                }
                for id in &sent.attachments {
                    self.compose.thumbnails.remove(id);
                }
                if showing {
                    let active = self.composer_owner.as_ref() == Some(&composer_key);
                    let mut draft = self.remote_drafts.get(&key).cloned().unwrap_or_default();
                    if active {
                        if self.composer.text == sent.raw_text {
                            self.composer.clear();
                            draft.clear();
                        } else {
                            // An edit made while the send was in flight is newer than the reply.
                            draft = self.composer.text.clone();
                        }
                    } else if draft == sent.raw_text {
                        draft.clear();
                    }
                    if let Some(view) = self.remote_agent.as_mut()
                        && view.send_request_id == request_id
                    {
                        view.sending = false;
                        view.send_error = None;
                    }
                    if draft.is_empty() {
                        self.remote_drafts.remove(&key);
                    } else {
                        self.remote_drafts.insert(key, draft);
                    }
                    self.refresh_remote_agent();
                } else if self
                    .remote_drafts
                    .get(&key)
                    .is_some_and(|draft| draft == &sent.raw_text)
                {
                    self.remote_drafts.remove(&key);
                }
            }
            Err(message) => {
                if sent.switches {
                    self.compose.sent_switches.remove(&composer_key);
                }
                if sent.queued {
                    self.rollback_remote_queued_send(&server_id, &agent_id, &sent);
                }
                if !showing {
                    return;
                }
                let Some(view) = self.remote_agent.as_mut() else {
                    return;
                };
                if view.send_request_id != request_id {
                    return;
                }
                view.sending = false;
                view.send_error = Some(message);
                let draft = if self.composer_owner.as_ref() == Some(&composer_key) {
                    self.composer.text.clone()
                } else {
                    self.remote_drafts.get(&key).cloned().unwrap_or_default()
                };
                if draft.is_empty() {
                    self.remote_drafts.remove(&key);
                } else {
                    self.remote_drafts.insert(key, draft);
                }
            }
        }
    }

    /// Undoes a failed queued remote send: removes its optimistic row and puts the message
    /// back into the remote composer.
    /// Whether a message moving the remote agent to another provider awaits its answer.
    pub(crate) fn remote_switch_in_flight(&self, server_id: &str, agent_id: &str) -> bool {
        self.remote_sends
            .get(&(server_id.to_owned(), agent_id.to_owned()))
            .is_some_and(|sent| sent.switches)
    }

    fn rollback_remote_queued_send(&mut self, server_id: &str, agent_id: &str, sent: &RemoteSend) {
        if !sent.queued {
            return;
        }
        let owner = queue_key(Some(server_id), agent_id);
        if let Some(queue) = self.queues.get_mut(&owner) {
            queue.rollback_enqueue(&sent.message_id);
        }
        let key = ComposerDraftKey::remote(server_id, agent_id);
        // Forced so a newer draft in the composer joins with the failed message instead of
        // dropping its text and attachments (#629).
        let _ = composer::put_back(
            self,
            &key,
            sent.text.clone(),
            sent.queued_attachments.clone(),
            true,
        );
    }

    fn fail_remote_message_send(&mut self, message: String) {
        if let Some(view) = self.remote_agent.as_mut()
            && view.sending
        {
            view.sending = false;
            view.send_error = Some(message);
        }
        // Pending sends are tracked apart from the view, so a queued message still comes back
        // as its agent's draft after the view was closed (#654).
        for ((server_id, agent_id), pending) in std::mem::take(&mut self.remote_sends) {
            self.rollback_remote_queued_send(&server_id, &agent_id, &pending);
        }
    }

    fn request_remote_agent(&mut self, before: Option<AgentTimelineCursor>) {
        self.next_remote_request = self.next_remote_request.wrapping_add(1);
        let request_id = self.next_remote_request;
        let Some(view) = self.remote_agent.as_mut() else {
            return;
        };
        view.request_id = request_id;
        view.loading = true;
        view.error = None;
        view.pending_before = before.clone();
        let server_id = view.server_id.clone();
        let agent_id = view.agent_id.clone();
        let connected = self.is_connected();
        let sent = connected
            && self.bridge_commands.as_ref().is_some_and(|commands| {
                commands
                    .send(crate::bridge::BridgeCommand::FetchRemoteAgent {
                        server_id,
                        agent_id,
                        request_id,
                        before,
                    })
                    .is_ok()
            });
        if !sent {
            let message = tr(self.settings.lang(), "ホストが接続されていません").to_owned();
            if let Some(view) = self.remote_agent.as_mut() {
                view.loading = false;
                view.error = Some(message);
            }
        }
    }

    /// Re-reads the displayed remote agent's latest page, for example when the window returns
    /// to the front so attention changes from while it was hidden are picked up.
    pub(crate) fn refresh_remote_agent(&mut self) {
        if !self.live_mode || !self.is_connected() {
            return;
        }
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        if view.live {
            // The live subscription already delivers changes; a page read is the fallback
            // for a host without live subscriptions or while the stream is reconnecting (#533).
            return;
        }
        if view
            .error
            .as_deref()
            .is_some_and(crate::bridge::agent_not_found)
        {
            // The host said the agent no longer exists; automatic reads would only repeat
            // that failure. A manual retry clears the error and reads again (#653).
            return;
        }
        if view.loading {
            // The in-flight read may predate an attention change made while hidden, so
            // re-read once it ends (#528).
            self.remote_agent_refresh_pending = true;
        } else {
            self.remote_agent_refresh_pending = false;
            self.request_remote_agent(None);
        }
    }

    /// Runs a refresh queued before a disconnect once the host is connected again (#547).
    pub(crate) fn resume_remote_agent_refresh(&mut self) {
        if !self.remote_agent_refresh_pending || !self.live_mode || !self.is_connected() {
            return;
        }
        let Some(view) = self.remote_agent.as_ref() else {
            self.remote_agent_refresh_pending = false;
            return;
        };
        if view.loading {
            return;
        }
        self.remote_agent_refresh_pending = false;
        self.request_remote_agent(None);
    }

    pub(crate) fn load_older_remote_agent(&mut self) {
        let Some(view) = &self.remote_agent else {
            return;
        };
        if view.loading || !view.has_older {
            return;
        }
        let Some(cursor) = view.start_cursor.clone() else {
            return;
        };
        self.request_remote_agent(Some(cursor));
    }

    pub(crate) fn retry_remote_agent(&mut self) {
        let Some(view) = &self.remote_agent else {
            return;
        };
        if view.loading || view.error.is_none() {
            return;
        }
        let before = view.pending_before.clone();
        self.request_remote_agent(before);
    }

    /// A host change aborts the bridge's host tasks without a `RemoteAgent` reply, so a
    /// pending read would stay loading forever. Supersede it and show a retryable error.
    pub(crate) fn fail_remote_agent_request(&mut self) {
        let message = tr(self.settings.lang(), "接続先のホストが変更されました").to_owned();
        // A different host is no longer the view's host, so its queued refresh is dropped (#547).
        self.fail_remote_agent_read(message.clone(), false);
        self.fail_remote_message_send(message);
        self.remote_permission_responses.clear();
        self.remote_agent_disconnected();
    }

    /// Supersedes an in-flight remote agent read and shows a retryable error, so a late
    /// reply cannot revive it and the loading state cannot stick.
    fn fail_remote_agent_read(&mut self, message: String, keep_refresh_pending: bool) {
        // A closed view, or one replaced by another agent or host, has nothing left to refresh.
        if !keep_refresh_pending || self.remote_agent.is_none() {
            self.remote_agent_refresh_pending = false;
        }
        if self.remote_agent.as_ref().is_none_or(|view| !view.loading) {
            return;
        }
        self.next_remote_request = self.next_remote_request.wrapping_add(1);
        let request_id = self.next_remote_request;
        if let Some(view) = self.remote_agent.as_mut() {
            view.request_id = request_id;
            view.loading = false;
            view.error = Some(message);
        }
    }

    /// Applies a remote agent read, ignoring replies for a superseded request or another view.
    pub(crate) fn apply_remote_agent(
        &mut self,
        server_id: String,
        agent_id: String,
        request_id: u64,
        result: Result<crate::bridge::RemoteAgentPage, String>,
    ) {
        if self.remote_agent.as_ref().is_none_or(|view| {
            view.request_id != request_id
                || view.server_id != server_id
                || view.agent_id != agent_id
        }) {
            return;
        }
        if let Ok(page) = &result
            && let Some(features) = &page.host_features
        {
            self.remote_host_features
                .insert(server_id.clone(), features.clone());
            self.retry_pending_browser_proxies();
        }
        let Some(view) = self.remote_agent.as_mut() else {
            return;
        };
        view.loading = false;
        let mut pending_permissions_updated = false;
        let read_ok = match result {
            Ok(page) => {
                let older = view.pending_before.take().is_some();
                let epoch_changed = match (&view.epoch, page.epoch.as_deref()) {
                    (Some(previous), Some(epoch)) => previous != epoch,
                    _ => false,
                };
                if epoch_changed {
                    // Rows of the previous epoch, including loaded older pages, are stale; the
                    // new epoch's page replaces them even when it does not reset (#545).
                    view.retirements.clear();
                    view.loaded_older = false;
                }
                if let Some(epoch) = page.epoch.as_deref() {
                    view.epoch = Some(epoch.to_owned());
                    for cut in &page.retirements {
                        view.retirements
                            .entry((epoch.to_owned(), cut.seq))
                            .or_insert(cut.retire_from_seq);
                    }
                }
                if epoch_changed || page.reset {
                    view.active_segment_start_seq = page.active_segment_start_seq;
                } else {
                    view.active_segment_start_seq = view
                        .active_segment_start_seq
                        .max(page.active_segment_start_seq);
                }
                let mut entries = page.entries;
                {
                    let retirements = &view.retirements;
                    entries.retain(|entry| !entry_retired(retirements, entry));
                    view.session
                        .timeline
                        .retain(|entry| !entry_retired(retirements, entry));
                }
                if epoch_changed || page.reset {
                    view.session.timeline = entries;
                    view.loaded_older = false;
                    view.start_cursor = page.start_cursor;
                    view.has_older = page.has_older && view.start_cursor.is_some();
                    view.retention = Default::default();
                } else if older {
                    view.retention
                        .merge_history(&mut view.session.timeline, entries, true);
                    view.loaded_older = true;
                    view.start_cursor = page.start_cursor;
                    view.has_older = page.has_older && view.start_cursor.is_some();
                } else if view.loaded_older {
                    // The timeline holds older pages that a tail read cannot reproduce, so
                    // merge the latest page into them instead of replacing them (#523).
                    if remote_tail_continues(&view.session.timeline, &entries) {
                        view.retention
                            .merge_history(&mut view.session.timeline, entries, true);
                    } else {
                        view.session.timeline = entries;
                        view.loaded_older = false;
                        view.start_cursor = page.start_cursor;
                        view.has_older = page.has_older && view.start_cursor.is_some();
                        view.retention = Default::default();
                    }
                } else if view.live {
                    // The live stream may already have delivered rows newer than this page;
                    // merge them instead of dropping them (#546).
                    if remote_tail_continues(&view.session.timeline, &entries) {
                        view.retention
                            .merge_history(&mut view.session.timeline, entries, false);
                    } else {
                        view.session.timeline = entries;
                        view.retention = Default::default();
                    }
                    view.start_cursor = page.start_cursor;
                    view.has_older = page.has_older && view.start_cursor.is_some();
                } else {
                    view.session.timeline = entries;
                    view.loaded_older = false;
                    view.start_cursor = page.start_cursor;
                    view.has_older = page.has_older && view.start_cursor.is_some();
                    view.retention = Default::default();
                }
                view.error = None;
                if let Some(title) = page.title.filter(|title| !title.trim().is_empty()) {
                    view.session.title = title;
                }
                if let Some(provider) = page.provider.filter(|provider| !provider.trim().is_empty())
                {
                    view.session.provider = provider;
                }
                if let Some(status) = page.status {
                    view.session.status = status;
                }
                if let Some(config) = page.config {
                    view.session.config = *config;
                }
                if let Some(cwd) = page.cwd {
                    view.session.config.cwd = cwd;
                }
                if let Some(workspace_id) = page.workspace_id.filter(|id| !id.trim().is_empty()) {
                    view.workspace_id = Some(workspace_id);
                }
                if let Some(requires_attention) = page.requires_attention {
                    view.session.requires_attention = requires_attention;
                    view.session.attention_reason = page.attention_reason;
                }
                // While the live subscription is active it is the source of truth for pending
                // permissions: a page read taken earlier (or before the request arrived) must
                // not drop the displayed card or its answer draft (#577).
                if let Some(pending) = page.pending_permissions
                    && !view.live
                {
                    view.pending_permissions = pending.into_iter().collect();
                    pending_permissions_updated = true;
                }
                apply_remote_page_capabilities(
                    view,
                    page.supports_rewind,
                    page.rewind_applies_live,
                    page.supports_rewind_conversation,
                    page.supports_rewind_files,
                    page.supports_rewind_both,
                );
                true
            }
            Err(message) => {
                view.error = Some(message);
                false
            }
        };
        if pending_permissions_updated {
            self.prune_remote_permission_state(&server_id, &agent_id);
        }
        if read_ok {
            // A read of the displayed agent that finds new attention clears it even when the
            // focus that opened the view was already acknowledged (#524).
            crate::notifications::acknowledge(self);
        }
        if self.remote_agent_refresh_pending {
            self.remote_agent_refresh_pending = false;
            self.request_remote_agent(None);
        }
    }

    /// Applies one live event for the displayed remote agent; events for another view are
    /// dropped. Rows, resets and rewinds use the same timeline rules as the local agent.
    pub(crate) fn apply_remote_agent_live(
        &mut self,
        server_id: &str,
        agent_id: &str,
        event: RemoteAgentLiveEvent,
    ) {
        let mut prune_permissions = false;
        if self
            .remote_agent
            .as_ref()
            .is_none_or(|view| view.server_id != server_id || view.agent_id != agent_id)
        {
            return;
        }
        if let RemoteAgentLiveEvent::Page(page) = &event
            && let Some(features) = &page.host_features
        {
            self.remote_host_features
                .insert(server_id.to_owned(), features.clone());
            self.retry_pending_browser_proxies();
        }
        let mut replaced = false;
        {
            let Some(view) = self.remote_agent.as_mut() else {
                return;
            };
            view.live = true;
            match event {
                RemoteAgentLiveEvent::Page(page) => {
                    replaced = apply_remote_agent_live_page(view, page);
                    prune_permissions = true;
                }
                RemoteAgentLiveEvent::Entry(entry) => {
                    if entry_retired(&view.retirements, &entry) {
                        return;
                    }
                    let trimmed = view
                        .retention
                        .apply_live_row(&mut view.session.timeline, entry);
                    // Trimming after pinned older pages drops rows in the middle, so the
                    // oldest shown row's cursor still points "load older" before the head (#657).
                    // Once a rewind removed the pinned rows, trimming drops from the head again
                    // and the oldest cursor must follow the new head (#680).
                    if let Some(cursor) = trimmed
                        && view.retention.head_dropped
                    {
                        view.start_cursor = Some(cursor);
                        view.has_older = true;
                    }
                }
                RemoteAgentLiveEvent::Rewind {
                    epoch,
                    seq,
                    retire_from_seq,
                } => {
                    if view
                        .epoch
                        .as_deref()
                        .is_some_and(|current| current != epoch)
                    {
                        return;
                    }
                    if let std::collections::btree_map::Entry::Vacant(slot) =
                        view.retirements.entry((epoch.clone(), seq))
                    {
                        slot.insert(retire_from_seq);
                        timeline::apply_rewind(
                            &mut view.session.timeline,
                            &epoch,
                            seq,
                            retire_from_seq,
                        );
                    }
                }
                RemoteAgentLiveEvent::PermissionRequested(request) => {
                    view.pending_permissions.push(request);
                    view.session.status = AgentStatus::WaitingForPermission;
                }
                RemoteAgentLiveEvent::PermissionResolved(permission_id) => {
                    view.pending_permissions
                        .0
                        .retain(|request| request.id != permission_id);
                    prune_permissions = true;
                }
                RemoteAgentLiveEvent::Status { status, turn_open } => {
                    view.session.status = status;
                    if let Some(turn_open) = turn_open {
                        view.session.turn_open = turn_open;
                    }
                    timeline::finalize_active_thought(&mut view.session.timeline);
                }
                RemoteAgentLiveEvent::Attention {
                    requires_attention,
                    attention_reason,
                } => {
                    view.session.requires_attention = requires_attention;
                    view.session.attention_reason = attention_reason;
                }
            }
        }
        if replaced {
            // A live replacement supersedes any page read still in flight, so a late reply for
            // the old epoch cannot roll the shown timeline back (#578).
            let current = self.remote_agent.as_ref().map_or(0, |view| view.request_id);
            let mut request_id = self.next_remote_request.wrapping_add(1);
            if request_id == current {
                request_id = request_id.wrapping_add(1);
            }
            self.next_remote_request = request_id;
            if let Some(view) = self.remote_agent.as_mut() {
                view.request_id = request_id;
                view.loading = false;
                view.pending_before = None;
            }
        }
        if prune_permissions {
            self.prune_remote_permission_state(server_id, agent_id);
        }
    }

    /// The live subscription ended; periodic page reads take over until it reconnects.
    pub(crate) fn apply_remote_agent_live_ended(
        &mut self,
        server_id: &str,
        agent_id: &str,
        error: String,
    ) {
        let Some(view) = self.remote_agent.as_mut() else {
            return;
        };
        if view.server_id != server_id || view.agent_id != agent_id {
            return;
        }
        view.live = false;
        view.error = Some(error);
    }

    pub(crate) fn request_archived_timeline(
        &mut self,
        id: &str,
        before: Option<AgentTimelineCursor>,
    ) {
        let controls = &mut self.history_controls;
        let Some(tab) = controls.archived_tabs.get_mut(id) else {
            return;
        };
        if controls.archived_reads.contains_key(id)
            || before != tab.start_cursor
            || (before.is_some() && !tab.has_older)
        {
            return;
        }
        let (reply, rx) = crate::bridge::ProjectReply::channel();
        if let Some(commands) = &self.bridge_commands
            && commands
                .send(crate::bridge::BridgeCommand::FetchArchivedTimeline {
                    agent_id: id.to_owned(),
                    before,
                    reply,
                })
                .is_ok()
        {
            controls.archived_reads.insert(id.to_owned(), rx);
        } else {
            tab.error = Some(tr(self.settings.lang(), "ホストが接続されていません").into());
        }
    }

    pub(crate) fn retry_archived_timeline(&mut self, id: &str) {
        if let Some(tab) = self.history_controls.archived_tabs.get(id)
            && tab.error.is_some()
        {
            self.request_archived_timeline(id, tab.start_cursor.clone());
        }
    }

    /// Every visible agent owns a distinct page. Track each one's scroll position,
    /// but keep older-history requests exclusive to the focused agent.
    pub(crate) fn poll_timeline_viewport(&mut self) -> bool {
        // This workspace poll runs after directory changes, even for background tabs.
        let mut changed = false;
        self.history_controls.archived_reads.retain(|id, rx| {
            let Some(tab) = self.history_controls.archived_tabs.get_mut(id) else {
                return false;
            };
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Ok(Ok(page)) => {
                    if tab.start_cursor.is_some() && !page.reset {
                        // Pin manually requested history beyond the rolling live row cap.
                        timeline::Retention::default().merge_history(
                            &mut tab.session.timeline,
                            page.entries,
                            true,
                        );
                    } else {
                        tab.session.timeline = page.entries;
                    }
                    tab.start_cursor = page.start_cursor;
                    tab.has_older = page.has_older && tab.start_cursor.is_some();
                    tab.error = None;
                }
                Ok(Err(message)) => tab.error = Some(message),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    tab.error = Some(tr(self.settings.lang(), "ホストが接続されていません").into());
                }
            }
            changed = true;
            false
        });
        changed
            | self.poll_files()
            | self.poll_file_images()
            | self.poll_explorer_search(std::time::Instant::now())
            | self.poll_agent_viewport()
    }

    pub(crate) fn poll_agent_viewport(&mut self) -> bool {
        let in_workspace = self.page == Page::Workspace;
        let mut changed = false;
        let connected = matches!(self.connection, ConnectionStatus::Connected { .. });
        let mut tabs = BTreeSet::new();
        if in_workspace
            && let Some(layout) = self.workspace_tabs.get(&self.selected_workspace)
            && matches!(layout.root, SplitNode::Group { .. })
        {
            for (pane, focused) in layout.panes() {
                if !focused && let Some(WorkspaceTabSlot::Agent(id)) = &pane.selected {
                    tabs.insert(id.clone());
                }
            }
        }
        let focused = in_workspace
            && self.active_tab == ActiveTab::Agent
            && self.compose.pending_selection.is_none();
        if focused {
            tabs.insert(self.selected_agent.clone());
        }
        for id in self.chats.agents().union(&tabs) {
            let partial = self.completes_turn(id);
            let Some(page) = self.timeline_pages.get_mut(id) else {
                continue;
            };
            let (moved, near_top) = page.poll_viewport(partial, tabs.contains(id), &self.chats);
            changed |= moved;
            if connected && near_top {
                changed |= self.load_older_timeline_for(id);
            }
        }
        changed
    }

    /// Whether to go on reading the newest turn, whose replies its footer copies. The newest page
    /// is shown first and may hold only the turn's end.
    fn completes_turn(&self, agent_id: &str) -> bool {
        self.agent_by_id(agent_id).is_some_and(|agent| {
            agent.timeline.len() < TURN_FILL_ROWS && timeline::lacks_newest_prompt(&agent.timeline)
        })
    }

    #[cfg(test)]
    pub(crate) fn load_older_timeline(&mut self) -> bool {
        self.load_older_timeline_for(&self.selected_agent.clone())
    }

    pub(crate) fn load_older_timeline_for(&mut self, agent_id: &str) -> bool {
        let Some(page) = self.timeline_pages.get(agent_id) else {
            return false;
        };
        let retry = page
            .requested_start
            .as_ref()
            .filter(|at| page.older_failed && page.is_boundary(at.seq))
            .map(|at| at.seq);
        let Some(seq) = retry.or_else(|| page.oldest()) else {
            return false;
        };
        self.load_timeline_before_for(agent_id, seq)
    }

    #[cfg(test)]
    pub(crate) fn load_timeline_before(&mut self, seq: u64) -> bool {
        self.load_timeline_before_for(&self.selected_agent.clone(), seq)
    }

    pub(crate) fn load_timeline_before_for(&mut self, agent_id: &str, seq: u64) -> bool {
        let Some(page) = self.timeline_pages.get_mut(agent_id) else {
            return false;
        };
        if page.older_request.is_some() || page.jump.is_some() || !page.is_boundary(seq) {
            return false;
        }
        let Some(mut cursor) = page.start_cursor.clone() else {
            return false;
        };
        cursor.seq = seq;
        page.requested_start = Some(cursor.clone());
        self.next_timeline_request += 1;
        let request_id = self.next_timeline_request;
        if self.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::FetchOlderTimeline {
                    agent_id: agent_id.to_owned(),
                    cursor,
                    request_id,
                })
                .is_ok()
        }) {
            page.older_request = Some(request_id);
        } else {
            page.fail_older();
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn retry_timeline(&mut self) {
        let agent_id = self.selected_agent.clone();
        self.retry_timeline_for(&agent_id);
    }

    pub(crate) fn retry_timeline_for(&mut self, agent_id: &str) {
        let Some(page) = self.timeline_pages.get_mut(agent_id) else {
            return;
        };
        if page.status() != TimelineLoad::Failed {
            return;
        }
        if page.load == TimelineLoad::Failed {
            if self.bridge_commands.as_ref().is_some_and(|commands| {
                commands
                    .send(BridgeCommand::RetryTimeline {
                        agent_id: agent_id.to_owned(),
                    })
                    .is_ok()
            }) {
                page.load = TimelineLoad::Retrying;
            }
        } else {
            self.load_older_timeline_for(agent_id);
        }
    }

    pub(crate) fn apply_timeline_retirements(
        &mut self,
        agent_id: &str,
        epoch: &str,
        cuts: &[paseo_protocol::AgentTimelineRetirement],
    ) {
        let page = self.timeline_pages.entry(agent_id.to_owned()).or_default();
        if page
            .start_cursor
            .as_ref()
            .is_some_and(|at| at.epoch != epoch)
        {
            return;
        }
        let mut new = Vec::new();
        for cut in cuts {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                page.retirements.entry((epoch.to_owned(), cut.seq))
            {
                slot.insert(cut.retire_from_seq);
                new.push(*cut);
            }
        }
        if new.is_empty() {
            return;
        }
        page.unsaved = true;
        page.prompts.clear();
        page.prompt_request = None;
        page.jump = None;
        page.outline.reset();
        page.forget_viewports();
        self.find.history_reset(agent_id);
        if let Some(rows) = self.agent_timeline_mut(agent_id) {
            for cut in new {
                timeline::apply_rewind(rows, epoch, cut.seq, cut.retire_from_seq);
            }
        }
    }

    /// Merges bridge-produced historical rows (in timeline order) into the rows already present
    /// (see [`timeline::merge_history`]). Returns true when they belong to the selected agent.
    pub(crate) fn merge_live_agent_history(
        &mut self,
        agent_id: &str,
        mut entries: Vec<TimelineEntry>,
        prepend: bool,
    ) -> bool {
        if let Some(page) = self.timeline_pages.get(agent_id) {
            entries.retain(|entry| !page.retired(entry));
        }
        // A replacement tail can be shorter than the window the user paged in.
        // Consume each cursor only when its page arrives, preferring persisted data.
        if let Some(saved) = self.replaced_metrics.get_mut(agent_id) {
            for entry in &mut entries {
                if let Some(position) = &entry.position
                    && let Some(metrics) = saved.remove(&(position.epoch.clone(), position.seq_end))
                    && entry.turn_metrics.is_empty()
                {
                    entry.turn_metrics = metrics;
                }
            }
            if saved.is_empty() {
                self.replaced_metrics.remove(agent_id);
            }
        }
        let mut retention = self
            .timeline_pages
            .get(agent_id)
            .map(|p| p.retention)
            .unwrap_or_default();
        // A group of work is named by its first call, which an older page can add to.
        let opened = prepend
            .then(|| self.agent_by_id(agent_id)?.timeline.first())
            .flatten()
            .map(|row| row.id.clone())
            .filter(|id| self.timeline_expanded.contains(&format!("work-{id}")));
        let Some(rows) = self.agent_timeline_mut(agent_id) else {
            return false;
        };
        let trimmed = retention.merge_history(rows, entries, prepend);
        let page = self.timeline_pages.entry(agent_id.to_owned()).or_default();
        page.unsaved = true;
        page.retention = retention;
        page.trimmed(trimmed);
        self.apply_pending_metrics(agent_id);
        if let Some(group) = opened.and_then(|id| self.work_group_of(agent_id, &id)) {
            self.timeline_expanded.insert(group);
        }
        self.selected_agent == agent_id
    }

    fn work_group_of(&self, agent_id: &str, row: &str) -> Option<String> {
        let agent = self.agent_by_id(agent_id)?;
        let at = agent.timeline.iter().position(|entry| entry.id == row)?;
        timeline::present_slots(
            &agent.timeline,
            &self.timeline_transforms.borrow().shown(agent_id),
            self.prompt_index(agent_id),
            agent.turn_running(),
            self.settings.auto_expand_reasoning,
            self.settings.turn_display_mode,
            &self.timeline_expanded,
        )
        .into_iter()
        .find(|slot| matches!(slot, timeline::Slot::Work { run, .. } if run.contains(&at)))
        .map(|slot| slot.key(&agent.timeline))
    }

    /// Drops the live timeline rows of an agent whose timeline the daemon
    /// replaced; the refetched history follows. Rows of `keep_epoch` are still
    /// current and stay, except what stands for seqs at or below `keep_after` when it is set.
    /// Returns true when it belongs to the selected agent.
    pub(crate) fn clear_live_agent_timeline(
        &mut self,
        agent_id: &str,
        keep_epoch: Option<&str>,
        keep_after: Option<u64>,
    ) -> bool {
        let Some(rows) = self.agent_timeline_mut(agent_id) else {
            return false;
        };
        let mut saved = BTreeMap::new();
        if let (Some(epoch), Some(through)) = (keep_epoch, keep_after) {
            for row in rows.iter() {
                if !row.turn_metrics.is_empty()
                    && let Some(position) = &row.position
                    && position.epoch == epoch
                    && position.seq <= through
                {
                    saved.insert(
                        (position.epoch.clone(), position.seq_end),
                        row.turn_metrics.clone(),
                    );
                }
            }
        }
        timeline::retain_after(rows, keep_epoch, keep_after);
        self.find.history_reset(agent_id);
        let TimelinePage {
            mut outline,
            mut retirements,
            ..
        } = self.timeline_pages.remove(agent_id).unwrap_or_default();
        retirements.retain(|(epoch, _), _| Some(epoch.as_str()) == keep_epoch);
        outline.reset();
        self.timeline_pages.insert(
            agent_id.to_owned(),
            TimelinePage {
                outline,
                retirements,
                load: TimelineLoad::Loading,
                ..Default::default()
            },
        );
        if keep_after.is_none() {
            self.pending_metrics.retain(|(id, _, _)| id != agent_id);
        }
        if saved.is_empty() {
            self.replaced_metrics.remove(agent_id);
        } else {
            self.replaced_metrics.insert(agent_id.to_owned(), saved);
        }
        self.selected_agent == agent_id
    }

    /// Appends, replaces or folds one bridge-produced live timeline row (see
    /// [`timeline::apply_live_row`]). Returns true when it belongs to the selected agent and the
    /// caller can update the visible viewport.
    pub(crate) fn append_live_agent_entry(&mut self, agent_id: &str, entry: TimelineEntry) -> bool {
        let page = self.timeline_pages.get(agent_id);
        if page.is_some_and(|page| page.retired(&entry)) {
            return false;
        }
        let mut retention = page.map(|p| p.retention).unwrap_or_default();
        let Some(rows) = self.agent_timeline_mut(agent_id) else {
            return false;
        };
        let prompt = entry.kind == TimelineKind::User;
        let trimmed = retention.apply_live_row(rows, entry);
        let page = self.timeline_pages.entry(agent_id.to_owned()).or_default();
        page.unsaved = true;
        page.retention = retention;
        page.trimmed(trimmed);
        if prompt {
            page.prompt_request = None;
        }
        self.apply_pending_metrics(agent_id);
        self.selected_agent == agent_id
    }

    pub(crate) fn finish_thought(&mut self, agent_id: &str) {
        if let Some(rows) = self.agent_timeline_mut(agent_id) {
            timeline::finalize_active_thought(rows);
        }
    }

    pub(crate) fn complete_turn_metrics(
        &mut self,
        agent_id: String,
        turn_id: Option<String>,
        metrics: Vec<AgentMetric>,
    ) {
        if metrics.is_empty()
            || self.agent_timeline_mut(&agent_id).is_some_and(|rows| {
                timeline::stamp_completed_turn_metrics(rows, turn_id.as_deref(), metrics.clone())
            })
        {
            return;
        }
        // Only a tagged turn can be matched safely after a later prompt arrives.
        let Some(turn_id) = turn_id else {
            return;
        };
        // A turn without any reply (or a removed agent) may never get an anchor.
        const MAX_PENDING: usize = 100;
        self.pending_metrics
            .retain(|(id, turn, _)| *id != agent_id || *turn != turn_id);
        if self.pending_metrics.len() >= MAX_PENDING {
            self.pending_metrics.pop_front();
        }
        self.pending_metrics.push_back((agent_id, turn_id, metrics));
    }

    fn apply_pending_metrics(&mut self, agent_id: &str) {
        if self.pending_metrics.is_empty() {
            return;
        }
        let Some(agent) = self
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.agents)
            .find(|agent| agent.id == agent_id)
        else {
            return;
        };
        self.pending_metrics.retain(|(id, turn, metrics)| {
            id != agent_id
                || !timeline::stamp_completed_turn_metrics(
                    &mut agent.timeline,
                    Some(turn),
                    metrics.clone(),
                )
        });
    }

    /// Adds or replaces one pending permission on the live projection. Returns true when the
    /// selected agent is affected.
    pub(crate) fn upsert_live_permission(
        &mut self,
        agent_id: &str,
        request: &PendingPermission,
    ) -> bool {
        let Some(agent) = self.agent_mut(&request.workspace_id, agent_id) else {
            return false;
        };
        agent.pending_permissions.push(request.clone());
        agent.status = AgentStatus::WaitingForPermission;
        self.selected_agent == agent_id
    }

    /// Removes a resolved permission from the live projection. Returns true when the selected
    /// agent is affected.
    pub(crate) fn resolve_live_permission(&mut self, agent_id: &str, permission_id: &str) -> bool {
        let key = (agent_id.to_owned(), permission_id.to_owned());
        self.permission_responses.remove(&key);
        self.permission_drafts.remove(&key);
        let mut affected = false;
        'workspaces: for workspace in &mut self.workspaces {
            for agent in &mut workspace.agents {
                if agent.id == agent_id {
                    let before = agent.pending_permissions.len();
                    agent
                        .pending_permissions
                        .0
                        .retain(|request| request.id != permission_id);
                    affected = before != agent.pending_permissions.len();
                    break 'workspaces;
                }
            }
        }
        affected && self.selected_agent == agent_id
    }

    /// Reconcile by identity. Only missing agents use the bridge's creation order.
    pub(crate) fn reconcile_workspace_tabs(&mut self) {
        let workspace_ids = self
            .workspaces
            .iter()
            .map(|ws| &ws.id)
            .collect::<BTreeSet<_>>();
        self.layout.dirty = true;
        self.layout.visits.retain(|id| workspace_ids.contains(id));
        let form = self.standalone_form();
        self.workspace_tabs
            .retain(|id, _| workspace_ids.contains(id) || (form && id.is_empty()));
        self.prune_workspace_browsers(false);
        let mut focus_changed = false;
        let mut promoted = false;
        let mut removed_panes = Vec::new();
        let displayed_host = displayed_host_id(self);
        for workspace in &self.workspaces {
            let layout = self.workspace_tabs.entry(workspace.id.clone()).or_default();
            let mut missing = workspace
                .agents
                .iter()
                .filter(|agent| !self.pending_archives.contains_key(&agent.id))
                .filter(|agent| {
                    agent.parent_agent_id.is_none() || !self.closed_child_tabs.contains(&agent.id)
                })
                .map(|agent| agent.id.as_str())
                .collect::<BTreeSet<_>>();
            let old_focus = layout.focused_pane_id;
            let old_selection = layout.focused().selected.clone();
            for pane in layout.update_panes(|pane| {
                pane.slots.retain_mut(|slot| match slot {
                    WorkspaceTabSlot::Agent(id) => missing.remove(id.as_str()),
                    WorkspaceTabSlot::PendingAgent(id) => {
                        if self.pending_archives.contains_key(id) {
                            return false;
                        }
                        if missing.remove(id.as_str()) {
                            if pane.selected.as_ref()
                                == Some(&WorkspaceTabSlot::PendingAgent(id.clone()))
                            {
                                promoted |=
                                    workspace.id == self.selected_workspace && pane.id == old_focus;
                                pane.selected = Some(WorkspaceTabSlot::Agent(id.clone()));
                            }
                            *slot = WorkspaceTabSlot::Agent(std::mem::take(id));
                        }
                        true
                    }
                    WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id }) => {
                        if let Some(url) = self.archived_browser_urls.remove(browser_id) {
                            self.browsers.insert(browser_id.clone(), {
                                let host = if workspace.server_id.trim().is_empty() {
                                    displayed_host.clone()
                                } else {
                                    workspace.server_id.clone()
                                };
                                crate::browser::BrowserState::new(&workspace.id, &host, Some(url))
                            });
                        }
                        true
                    }
                    WorkspaceTabSlot::Other(_) => true,
                });
            }) {
                removed_panes.push((workspace.id.clone(), pane));
            }
            // Wait for the create response to identify which upsert belongs
            // in a draft slot, even when its pane has lost focus.
            if !self
                .compose
                .creating
                .keys()
                .any(|key| key.workspace_id == workspace.id)
            {
                let dest = if workspace.id == self.selected_workspace {
                    layout.focused_pane_id
                } else {
                    layout.panes().next().unwrap().0.id
                };
                let pane = layout.pane_mut(dest).unwrap();
                for agent in &workspace.agents {
                    if !agent.background && missing.remove(agent.id.as_str()) {
                        pane.slots.push(WorkspaceTabSlot::Agent(agent.id.clone()));
                    }
                }
                pane.repair_selection();
            }
            focus_changed |= workspace.id == self.selected_workspace
                && (old_focus != layout.focused_pane_id
                    || old_selection != layout.focused().selected);
        }
        for (workspace, pane) in removed_panes {
            self.forget_pane_toolbar_density(&workspace, pane);
        }
        if let Some((ws, id)) = &self.layout.maximized_pane
            && self
                .workspace_tabs
                .get(ws)
                .and_then(|layout| layout.root.pane(*id))
                .is_none()
        {
            self.layout.maximized_pane = None;
        }
        if focus_changed {
            // Listing the selected agent refreshes focus without changing the close target.
            let actions = std::mem::take(&mut self.tab_actions);
            self.reconcile_pane_focus();
            if promoted {
                self.tab_actions.restore_confirmation(actions);
            }
        }
    }

    fn first_workspace_agent(&self, workspace_id: &str) -> String {
        self.workspace_tabs
            .get(workspace_id)
            .and_then(|layout| {
                layout
                    .focused()
                    .slots
                    .iter()
                    .find_map(WorkspaceTabSlot::listed_agent)
            })
            .unwrap_or_default()
            .to_owned()
    }

    /// The selected workspace's tab strip, including slots awaiting their first listing.
    pub fn selected_workspace_tabs(&self) -> &[WorkspaceTabSlot] {
        self.workspace_tabs
            .get(&self.selected_workspace)
            .map(|layout| layout.focused().slots.as_slice())
            .unwrap_or_default()
    }

    /// Falls back to the agent tab when the active tab is no longer open in the selected
    /// workspace.
    fn normalize_active_tab(&mut self) {
        if let ActiveTab::Other(tab) = &self.active_tab
            && !self
                .selected_workspace_tabs()
                .contains(&WorkspaceTabSlot::Other(tab.clone()))
        {
            self.active_tab = ActiveTab::Agent;
        }
    }

    /// The plugin workspace panels the "+" menu offers for the selected workspace: the live
    /// runtime's panels rendered for it, or the mock counter panel (while its plugin is enabled,
    /// as a disabled live plugin has no runtime) outside live mode.
    pub fn available_plugin_panels(&self) -> Vec<PluginPanelEntry> {
        if !self.live_mode {
            return self
                .plugins
                .iter()
                .filter(|plugin| plugin.id == MOCK_COUNTER_PLUGIN_ID && plugin.enabled)
                .map(|plugin| PluginPanelEntry {
                    plugin_id: plugin.id.clone(),
                    panel_id: MOCK_COUNTER_PANEL_ID.to_owned(),
                    agent_id: None,
                    title: MOCK_COUNTER_PANEL_TITLE.to_owned(),
                    icon: None,
                })
                .collect();
        }
        self.plugin_runtime_snapshots
            .iter()
            .flat_map(|plugin| plugin.panels.iter())
            .filter(|panel| {
                panel.workspace_id == self.selected_workspace
                    && panel.location == "workspace"
                    && panel.agent_id.is_none()
            })
            .map(|panel| PluginPanelEntry {
                plugin_id: panel.plugin_id.clone(),
                panel_id: panel.panel_id.clone(),
                agent_id: panel.agent_id.clone(),
                title: panel.title.clone(),
                icon: panel.icon.clone(),
            })
            .collect()
    }

    pub(crate) fn explorer_plugin_panels(
        &self,
    ) -> impl Iterator<Item = &PluginWorkspacePanelSnapshot> {
        self.plugin_runtime_snapshots
            .iter()
            .flat_map(|plugin| &plugin.panels)
            .filter(|panel| {
                panel.workspace_id == self.selected_workspace
                    && panel.location == "explorer"
                    && panel.agent_id.is_none()
            })
    }

    pub(crate) fn plugin_panel(
        &self,
        plugin_id: &str,
        panel_id: &str,
        agent_id: Option<&str>,
        location: &str,
    ) -> Option<&PluginWorkspacePanelSnapshot> {
        self.plugin_runtime_snapshots
            .iter()
            .filter(|plugin| plugin.plugin_id == plugin_id)
            .flat_map(|plugin| plugin.panels.iter())
            .find(|panel| {
                panel.workspace_id == self.selected_workspace
                    && panel.panel_id == panel_id
                    && panel.location == location
                    && panel.agent_id.as_deref() == agent_id
            })
    }

    pub(crate) fn shown_settings_screen(&self) -> Option<&PluginWorkspacePanelSnapshot> {
        self.active_settings_screen()
            .filter(|_| self.mounted_settings_screen.is_some())
    }

    /// The user dismissed the popover of one of the plugin's sidebar items.
    pub(crate) fn close_sidebar_popover(&mut self, plugin_id: &str) {
        self.plugin_surfaces.retain(|panel| {
            panel.plugin_id != plugin_id || panel.location != crate::plugin_panel::SIDEBAR_POPOVER
        });
        if let Some(commands) = &self.bridge_commands {
            let command = BridgeCommand::ClosePluginSidebarPopover(plugin_id.to_owned());
            let _ = commands.send(command);
        }
    }

    /// The tab's plugin panel, when it has unsaved changes.
    pub(crate) fn modified_plugin_panel(
        &self,
        tab: &WorkspaceTab,
    ) -> Option<&PluginWorkspacePanelSnapshot> {
        let WorkspaceTab::PluginPanel {
            plugin_id,
            panel_id,
            agent_id,
        } = tab
        else {
            return None;
        };
        self.plugin_panel(plugin_id, panel_id, agent_id.as_deref(), "workspace")
            .filter(|panel| panel.modified)
    }

    pub(crate) fn plugin_agent_available(&self, agent_id: &str) -> bool {
        self.selected_workspace()
            .is_some_and(|ws| ws.agents.iter().any(|agent| agent.id == agent_id))
    }

    /// The title a plugin panel tab shows: its panel's title, or its plugin's.
    pub fn plugin_panel_title(
        &self,
        plugin_id: &str,
        panel_id: &str,
        agent_id: Option<&str>,
    ) -> String {
        if !self.live_mode
            && plugin_id == MOCK_COUNTER_PLUGIN_ID
            && panel_id == MOCK_COUNTER_PANEL_ID
        {
            return MOCK_COUNTER_PANEL_TITLE.to_owned();
        }
        self.plugin_panel(plugin_id, panel_id, agent_id, "workspace")
            .map(PluginWorkspacePanelSnapshot::tab_title)
            .or_else(|| {
                self.plugins
                    .iter()
                    .find(|plugin| plugin.id == plugin_id)
                    .map(|plugin| plugin.title.clone())
            })
            .unwrap_or_else(|| plugin_id.to_owned())
    }

    pub(crate) fn available_editors(&self) -> impl Iterator<Item = &EditorTarget> {
        let xcode = self.xcode_available
            && self.xcode_root.as_deref() == self.selected_workspace().map(|w| w.path.as_str());
        self.editors
            .iter()
            .filter(move |editor| editor.id != "xcode" || xcode)
    }

    /// Directory projections use this filter. Keep the full cache for active tabs,
    /// in-flight operations and toggling visibility without another subscription.
    pub(crate) fn visible_workspaces(&self) -> impl Iterator<Item = &Workspace> {
        self.workspaces
            .iter()
            .filter(|w| self.sidebar_layout.show_background || !w.background)
    }
    pub(crate) fn host_supports(&self, feature: &str) -> bool {
        self.server_info
            .as_ref()
            .is_some_and(|server| server.features.contains(feature))
    }

    /// Features of the managing daemon (connected hosts and host settings).
    pub(crate) fn manager_supports(&self, feature: &str) -> bool {
        self.manager_server_info
            .as_ref()
            .or(self.server_info.as_ref())
            .is_some_and(|server| server.features.contains(feature))
    }

    pub fn selected_workspace(&self) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == self.selected_workspace)
    }

    pub fn selected_agent(&self) -> Option<&AgentSession> {
        if self.compose.pending_selection.is_some() {
            return None;
        }
        self.selected_workspace().and_then(|workspace| {
            workspace
                .agents
                .iter()
                .find(|agent| agent.id == self.selected_agent)
        })
    }

    /// The composer the main pane shows: the remote agent's, a draft tab's, the selected
    /// agent's, or a workspace without agents' draft.
    /// Makes room for the New workspace form, which the first directory must not replace with
    /// the last session's workspace.
    pub(crate) fn leave_workspace(&mut self) {
        self.close_remote_agent();
        self.selected_workspace.clear();
        self.initial_project = None;
        self.layout.explicit = true;
    }

    /// Whether the New workspace form is open without a workspace to hold its tab.
    pub(crate) fn standalone_form(&self) -> bool {
        self.selected_workspace.is_empty()
            && matches!(
                self.active_tab,
                ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
            )
    }

    pub(crate) fn selected_composer_key(&self) -> Option<ComposerDraftKey> {
        self.chat_composer_key()
            .or_else(|| self.workspace_composer_key())
    }

    /// The composer of the workspace's own pane, also while a plugin's chat has the keys.
    pub(crate) fn workspace_composer_key(&self) -> Option<ComposerDraftKey> {
        if let Some(view) = &self.remote_agent {
            return Some(ComposerDraftKey::remote(&view.server_id, &view.agent_id));
        }
        if let ActiveTab::Other(WorkspaceTab::NewWorkspace { id }) = &self.active_tab
            && self.standalone_form()
        {
            return Some(ComposerDraftKey::draft_tab("", *id));
        }
        let workspace = self.selected_workspace()?;
        if self.compose.pending_selection.is_some() {
            return None;
        }
        if let ActiveTab::Other(WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id }) =
            &self.active_tab
        {
            return Some(ComposerDraftKey::draft_tab(&workspace.id, *id));
        }
        match self.selected_agent() {
            Some(agent) => Some(ComposerDraftKey::new(&workspace.id, &agent.id)),
            None if self
                .selected_workspace_tabs()
                .iter()
                .all(|tab| tab.listed_agent().is_none()) =>
            {
                Some(ComposerDraftKey::empty_workspace(&workspace.id))
            }
            None => None,
        }
    }

    /// The pane showing `owner` in a split workspace, or `None` when it is unsplit or not shown.
    /// A plugin's chat stands for a pane of its own.
    fn composer_pane_id(&self, owner: &ComposerDraftKey) -> Option<u64> {
        if owner.chat.is_some() {
            return owner.chat;
        }
        if owner.is_remote() || owner.workspace_id != self.selected_workspace {
            return None;
        }
        let layout = self.selected_workspace_layout()?;
        if !matches!(layout.root, SplitNode::Group { .. }) {
            return None;
        }
        layout.panes().find_map(|(pane, _)| {
            let matches = match pane.selected.as_ref() {
                Some(WorkspaceTabSlot::Agent(agent_id)) => *agent_id == owner.agent_id,
                Some(WorkspaceTabSlot::Other(
                    WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id },
                )) => owner == &ComposerDraftKey::draft_tab(&owner.workspace_id, *id),
                Some(_) => false,
                None => {
                    pane.slots.is_empty()
                        && owner == &ComposerDraftKey::empty_workspace(&owner.workspace_id)
                }
            };
            matches.then_some(pane.id)
        })
    }

    /// An owner's composer element key. A split pane carries its pane id and a remote composer
    /// its host, so every pane's editor keeps its own identity across focus changes.
    fn composer_key_for(&self, owner: &ComposerDraftKey, key: &str) -> String {
        if let Some(server_id) = &owner.server_id {
            return format!("remote-composer-{server_id}-{key}");
        }
        match self.composer_pane_id(owner) {
            Some(pane) => crate::view::pane_key(Some(pane), key),
            None => key.to_owned(),
        }
    }

    /// The text input key of `owner`'s composer. A remote composer includes its host so it
    /// never shares focus with a local composer; a split pane includes its pane id.
    pub(crate) fn composer_input_key(&self, owner: &ComposerDraftKey) -> String {
        if let Some(server_id) = &owner.server_id {
            return format!("remote-composer-{server_id}");
        }
        self.composer_key_for(owner, crate::view::COMPOSER_INPUT_KEY)
    }

    /// Whether `owner` is the composer the active workspace tab shows.
    pub(crate) fn composer_is_selected(&self, owner: &ComposerDraftKey) -> bool {
        self.selected_composer_key().as_ref() == Some(owner)
    }

    /// Makes `owner`'s split pane active, if `owner` is shown in one; returns whether `owner`
    /// is now the selected composer.
    pub(crate) fn activate_composer_owner(&mut self, owner: &ComposerDraftKey) -> bool {
        if !self.composer_is_selected(owner) {
            if owner.chat.is_none() {
                self.release_chat();
            }
            if let Some(pane) = self.composer_pane_id(owner) {
                self.focus_pane(pane);
            }
        }
        self.composer_is_selected(owner)
    }

    /// Activates `owner`'s pane after its TextArea gained keyboard focus. Rune synced the
    /// focused flag into the parked editor before the focus callback ran; switching the active
    /// composer copies the previous active editor's (unfocused) flag over it, so restore it.
    pub(crate) fn focus_composer_owner(&mut self, owner: &ComposerDraftKey) -> bool {
        if !self.activate_composer_owner(owner) {
            return false;
        }
        self.composer_mut_for(owner).focused = true;
        true
    }

    /// A composer element key of the active composer, scoped like [`Self::composer_input_key`].
    pub(crate) fn composer_key(&self, key: &str) -> String {
        match self.selected_composer_key() {
            Some(owner) => self.composer_key_for(&owner, key),
            None => match &self.remote_agent {
                Some(view) => format!("remote-composer-{}-{}", view.server_id, key),
                None => key.to_owned(),
            },
        }
    }

    // ServerIdentity precedes the directory. Match connect_layout's endpoint
    // fallback and retain the namespace during a disconnect.
    pub(crate) fn connect_drafts(&mut self, server_id: &str, endpoint: &str) {
        let server = if server_id.is_empty() {
            endpoint
        } else {
            server_id
        };
        if self.draft_server.as_deref() == Some(server) {
            return;
        }
        self.flush_composer();
        self.composer_drafts.retain(|key, _| key.is_draft());
        self.parked_composers.retain(|key, _| key.is_draft());
        self.compose.fullscreen_owners.retain(|key| key.is_draft());
        if self
            .composer_owner
            .as_ref()
            .is_some_and(|key| !key.is_draft())
        {
            self.composer_owner = None;
            self.composer.clear();
            self.recalled_prompt = None;
        }
        self.draft_server = Some(server.to_owned());
    }

    fn storage_key(&self, key: &ComposerDraftKey) -> Option<String> {
        if key.is_draft() || key.is_remote() {
            return None;
        }
        Some(format!(
            "agent:{}:{}",
            self.draft_server.as_ref()?,
            key.agent_id
        ))
    }

    pub(crate) fn composer_changed(&mut self, tx: &mut rune::Tx) {
        self.composer_text_changed(None, tx);
    }

    pub(crate) fn composer_text_changed(&mut self, recall: Option<usize>, tx: &mut rune::Tx) {
        self.recalled_prompt = recall;
        crate::completion::refresh(self, tx);
        if self
            .composer_owner
            .as_ref()
            .is_some_and(|key| !key.is_draft())
        {
            let delay = std::time::Duration::from_millis(400);
            self.draft_deadline = Some(std::time::Instant::now() + delay);
            tx.wake_after(delay);
        }
    }

    pub(crate) fn poll_composer_draft(&mut self, tx: &mut rune::Tx) {
        if let Some(deadline) = self.draft_deadline {
            if let Some(delay) = deadline.checked_duration_since(std::time::Instant::now()) {
                tx.wake_after(delay);
            } else {
                self.flush_composer();
            }
        }
    }

    pub(crate) fn flush_composer(&mut self) {
        if self.draft_deadline.take().is_some()
            && let Some(key) = self
                .composer_owner
                .as_ref()
                .and_then(|k| self.storage_key(k))
        {
            self.prefs.save_agent_draft(&key, &self.composer.text);
        }
    }

    fn persist_composer_replacement(&mut self, key: &ComposerDraftKey, text: &str) {
        if self.composer_owner.as_ref() == Some(key) {
            self.recalled_prompt = None;
            self.draft_deadline = None;
        }
        if let Some(storage_key) = self.storage_key(key) {
            self.prefs.save_agent_draft(&storage_key, text);
        }
    }

    /// Clears a sent composer's text and attachments.
    pub(crate) fn clear_composer_draft(&mut self, key: &ComposerDraftKey) {
        self.parked_composers.remove(key);
        self.compose.fullscreen_owners.remove(key);
        if let Some(server_id) = &key.server_id {
            let remote_key = (server_id.clone(), key.agent_id.clone());
            if self.composer_owner.as_ref() == Some(key) {
                self.composer.clear();
            }
            self.remote_drafts.remove(&remote_key);
            self.compose.drop_attachments(key);
            return;
        }
        self.persist_composer_replacement(key, "");
        self.composer_drafts.remove(key);
        if self.composer_owner.as_ref() == Some(key) {
            self.composer.clear();
        }
        self.compose.drop_attachments(key);
    }

    /// `key`'s composer text, shown or stored.
    pub(crate) fn composer_text(&self, key: &ComposerDraftKey) -> &str {
        if self.composer_owner.as_ref() == Some(key) {
            return self.composer.text.as_str();
        }
        if let Some(server_id) = &key.server_id {
            return self
                .remote_drafts
                .get(&(server_id.clone(), key.agent_id.clone()))
                .map_or("", String::as_str);
        }
        self.composer_drafts.get(key).map_or("", String::as_str)
    }

    /// [`Self::composer_text`], also of an agent whose saved draft was not opened yet.
    pub(crate) fn saved_composer_text(&self, key: &ComposerDraftKey) -> std::borrow::Cow<'_, str> {
        let text = self.composer_text(key);
        if text.is_empty()
            && !self.composer_drafts.contains_key(key)
            && self.composer_owner.as_ref() != Some(key)
            && let Some(saved) = self
                .storage_key(key)
                .and_then(|key| self.prefs.agent_draft(&key))
        {
            return saved.into();
        }
        text.into()
    }

    /// Whether `owner`'s composer is on the screen, in the focused pane or another one.
    pub(crate) fn composer_is_shown(&self, owner: &ComposerDraftKey) -> bool {
        match owner.chat {
            Some(id) => self.chats.contains(id),
            None => {
                self.page == Page::Workspace
                    // Also while a plugin's chat has the keys.
                    && (self.workspace_composer_key().as_ref() == Some(owner)
                        || self.composer_pane_id(owner).is_some())
            }
        }
    }

    /// A view snapshot of `owner`'s editor for its keyed `TextArea`.
    pub(crate) fn composer_editor_snapshot(&self, owner: &ComposerDraftKey) -> TextEdit {
        if self.composer_owner.as_ref() == Some(owner) {
            return self.composer.clone();
        }
        if let Some(editor) = self.parked_composers.get(owner) {
            return editor.clone();
        }
        TextEdit::new(self.composer_text(owner).to_owned())
    }

    /// The editor `owner`'s composer edits, switching the active editor only when `owner` is
    /// selected. An edit event from an unfocused pane stays on that pane's own parked editor.
    pub(crate) fn composer_mut_for(&mut self, owner: &ComposerDraftKey) -> &mut TextEdit {
        if self.composer_owner.as_ref() != Some(owner)
            && self.selected_composer_key().as_ref() == Some(owner)
        {
            self.sync_composer_owner();
        }
        if self.composer_owner.as_ref() == Some(owner) {
            return &mut self.composer;
        }
        if !self.parked_composers.contains_key(owner) {
            let editor = TextEdit::new(self.composer_text(owner).to_owned());
            self.parked_composers.insert(owner.clone(), editor);
        }
        self.parked_composers
            .get_mut(owner)
            .expect("parked composer editor")
    }

    /// Refreshes the active composer's completion draft, or stores an unfocused pane's edit in
    /// its draft map without touching the active pane's composer.
    pub(crate) fn composer_changed_for(&mut self, owner: &ComposerDraftKey, tx: &mut rune::Tx) {
        if self.composer_owner.as_ref() == Some(owner) {
            self.composer_text_changed(None, tx);
            return;
        }
        let text = self
            .parked_composers
            .get(owner)
            .map(|editor| editor.text.clone());
        let Some(text) = text else {
            return;
        };
        if let Some(server_id) = &owner.server_id {
            let key = (server_id.clone(), owner.agent_id.clone());
            if text.is_empty() {
                self.remote_drafts.remove(&key);
            } else {
                self.remote_drafts.insert(key, text);
            }
        } else if text.is_empty() {
            self.composer_drafts.remove(owner);
        } else {
            self.composer_drafts.insert(owner.clone(), text);
        }
    }

    /// Whether `key`'s composer has neither text nor attachments.
    pub(crate) fn composer_is_empty(&self, key: &ComposerDraftKey) -> bool {
        self.composer_text(key).is_empty()
            && self
                .compose
                .attachments
                .get(key)
                .is_none_or(|attachments| attachments.is_empty())
    }

    /// Replaces `key`'s composer text, shown or stored.
    pub(crate) fn set_composer_text(&mut self, key: &ComposerDraftKey, text: String) {
        if let Some(server_id) = &key.server_id {
            let remote_key = (server_id.clone(), key.agent_id.clone());
            if self.composer_owner.as_ref() == Some(key) {
                self.composer.replace_text(text.clone());
            } else {
                self.sync_parked_composer_text(key, &text);
            }
            if text.is_empty() {
                self.remote_drafts.remove(&remote_key);
            } else {
                self.remote_drafts.insert(remote_key, text);
            }
            return;
        }
        self.persist_composer_replacement(key, &text);
        if self.composer_owner.as_ref() == Some(key) {
            self.composer.replace_text(text);
        } else {
            self.sync_parked_composer_text(key, &text);
            if text.is_empty() {
                self.composer_drafts.remove(key);
            } else {
                self.composer_drafts.insert(key.clone(), text);
            }
        }
    }

    /// Keeps a parked, inactive editor's text beside the draft maps' text.
    fn sync_parked_composer_text(&mut self, key: &ComposerDraftKey, text: &str) {
        if text.is_empty() {
            self.parked_composers.remove(key);
        } else if let Some(editor) = self.parked_composers.get_mut(key) {
            editor.replace_text(text);
        }
    }

    pub(crate) fn agent_by_id(&self, agent_id: &str) -> Option<&AgentSession> {
        self.workspaces
            .iter()
            .flat_map(|workspace| &workspace.agents)
            .find(|agent| agent.id == agent_id)
    }

    /// The agent with `agent_id` in any workspace.
    pub(crate) fn agent_by_id_mut(&mut self, agent_id: &str) -> Option<&mut AgentSession> {
        self.workspaces
            .iter_mut()
            .flat_map(|workspace| workspace.agents.iter_mut())
            .find(|agent| agent.id == agent_id)
    }

    fn store_active_composer_draft(&mut self) {
        let Some(owner) = self.composer_owner.clone() else {
            return;
        };
        if let Some(server_id) = &owner.server_id {
            let remote_key = (server_id.clone(), owner.agent_id.clone());
            if self.composer.text.is_empty() {
                self.remote_drafts.remove(&remote_key);
            } else {
                self.remote_drafts
                    .insert(remote_key, self.composer.text.clone());
            }
        } else if self.composer.text.is_empty() {
            self.composer_drafts.remove(&owner);
        } else {
            self.composer_drafts
                .insert(owner.clone(), self.composer.text.clone());
        }
        let focused = self.composer.focused;
        let mut editor = std::mem::take(&mut self.composer);
        editor.focused = false;
        editor.cancel_composition();
        self.composer.focused = focused;
        self.parked_composers.insert(owner, editor);
    }

    pub(crate) fn sync_composer_owner(&mut self) {
        self.remember_workspace_tab();
        if self.live_mode {
            self.sync_changes();
            self.sync_timeline_selection(false);
        }
        self.sync_review();
        let selected = self.selected_composer_key();
        if self.composer_owner.as_ref() == selected.as_ref() {
            return;
        }
        self.turn_overlay.dismiss();
        self.compose.lightbox = None;
        self.flush_composer();
        self.recalled_prompt = None;
        self.compose.completion.close();
        if self.compose.fullscreen
            && let Some(owner) = &self.composer_owner
        {
            self.compose.fullscreen_owners.insert(owner.clone());
        }
        self.compose.fullscreen = false;
        self.store_active_composer_draft();
        let restored = selected
            .as_ref()
            .and_then(|key| {
                if let Some(server_id) = &key.server_id {
                    return self
                        .remote_drafts
                        .remove(&(server_id.clone(), key.agent_id.clone()));
                }
                self.composer_drafts
                    .remove(key)
                    .or_else(|| self.prefs.agent_draft(&self.storage_key(key)?))
            })
            .unwrap_or_default();
        let parked = selected
            .as_ref()
            .and_then(|key| self.parked_composers.remove(key));
        let focused = self.composer.focused;
        match parked {
            Some(mut editor) => {
                if editor.text != restored {
                    editor.replace_text(restored);
                }
                editor.focused = focused;
                self.composer = editor;
            }
            None => self.composer.replace_text(restored),
        }
        self.composer_owner = selected;
        if let Some(owner) = &self.composer_owner
            && self.compose.fullscreen_owners.remove(owner)
        {
            self.compose.fullscreen = true;
        }
        composer::ensure_draft_controls(self);
    }

    pub(crate) fn selected_composer_mut(&mut self) -> &mut TextEdit {
        self.sync_composer_owner();
        &mut self.composer
    }

    /// Runs `render` with `selected_permissions` reading `agent_id` in `workspace_id`, then
    /// restores the selected agent. Used to draw an unfocused pane's permission cards.
    pub(crate) fn with_permission_target<T>(
        &self,
        workspace_id: &str,
        agent_id: &str,
        render: impl FnOnce() -> T,
    ) -> T {
        let previous = self
            .permission_render_target
            .replace(Some((workspace_id.to_owned(), agent_id.to_owned())));
        let result = render();
        self.permission_render_target.replace(previous);
        result
    }

    pub(crate) fn selected_permissions(&self) -> impl Iterator<Item = &PendingPermission> {
        let render_target = self.permission_render_target.borrow().clone();
        let agent = match &render_target {
            Some((workspace_id, agent_id)) => self
                .workspaces
                .iter()
                .find(|workspace| &workspace.id == workspace_id)
                .and_then(|workspace| workspace.agents.iter().find(|agent| &agent.id == agent_id)),
            None => self.selected_agent(),
        };
        let target = render_target.or_else(|| {
            self.selected_agent()
                .map(|agent| (self.selected_workspace.clone(), agent.id.clone()))
        });
        let requests = if self.live_mode {
            agent.map_or(&[][..], |a| &a.pending_permissions[..])
        } else {
            self.pending_permission.as_slice()
        };
        requests.iter().filter(move |r| {
            target
                .as_ref()
                .is_some_and(|(workspace_id, agent_id)| r.belongs_to(workspace_id, agent_id))
        })
    }

    pub(crate) fn agent_mut(
        &mut self,
        workspace_id: &str,
        agent_id: &str,
    ) -> Option<&mut AgentSession> {
        self.workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| {
                workspace
                    .agents
                    .iter_mut()
                    .find(|agent| agent.id == agent_id)
            })
    }

    pub fn agent_status(&self, workspace_id: &str, agent_id: &str) -> Option<AgentStatus> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.agents.iter().find(|agent| agent.id == agent_id))
            .map(|agent| agent.status)
    }

    fn next_entry_id(&mut self) -> String {
        let id = format!("entry-{}", self.next_timeline_seq);
        self.next_timeline_seq += 1;
        id
    }

    fn append_agent_entry(
        &mut self,
        workspace_id: &str,
        agent_id: &str,
        kind: TimelineKind,
        title: &str,
        body: String,
        streaming: bool,
    ) {
        let id = self.next_entry_id();
        if let Some(agent) = self.agent_mut(workspace_id, agent_id) {
            agent.timeline.push(TimelineEntry {
                id,
                kind,
                title: title.to_owned(),
                body,
                time: "mock".to_owned(),
                streaming,
                notice: (kind == TimelineKind::System).then_some(NoticeLevel::Info),
                ..TimelineEntry::default()
            });
        }
    }

    pub(crate) fn append_selected_entry(
        &mut self,
        kind: TimelineKind,
        title: &str,
        body: String,
        streaming: bool,
    ) {
        let workspace_id = self.selected_workspace.clone();
        let agent_id = self.selected_agent.clone();
        self.append_agent_entry(&workspace_id, &agent_id, kind, title, body, streaming);
    }

    pub(crate) fn set_agent_status(
        &mut self,
        workspace_id: &str,
        agent_id: &str,
        status: AgentStatus,
    ) {
        if let Some(agent) = self.agent_mut(workspace_id, agent_id) {
            agent.status = status;
            // A mock agent streams only inside a turn.
            agent.turn_open = status == AgentStatus::Streaming;
            if !status.can_interrupt() {
                self.compose.cancelling.remove(agent_id);
            }
        }
    }

    fn stop_streaming_entries(&mut self, workspace_id: &str, agent_id: &str) {
        if let Some(agent) = self.agent_mut(workspace_id, agent_id) {
            for entry in &mut agent.timeline {
                entry.streaming = false;
            }
        }
    }

    /// Ends a mock agent's tool calls still running (only `call_id`'s when given) with
    /// `status`: nothing else finishes them once the mock turn is over.
    fn finish_mock_tool_calls(
        &mut self,
        workspace_id: &str,
        agent_id: &str,
        call_id: Option<&str>,
        status: ToolStatus,
    ) {
        let Some(agent) = self.agent_mut(workspace_id, agent_id) else {
            return;
        };
        for entry in &mut agent.timeline {
            let Some(tool) = entry.tool.as_mut() else {
                continue;
            };
            if tool.status == ToolStatus::Running
                && call_id.is_none_or(|call_id| tool.call_id == call_id)
            {
                tool.status = status;
                entry.body = timeline::tool_body(status);
                entry.streaming = false;
            }
        }
    }

    /// The streaming scene's reply: the README update the mock agent is writing.
    pub(crate) const MOCK_README_REPLY: &'static str = "## README の更新\n\n`README.md` にフィルタの書式を追記しています。\n\n- `author.acct` の指定方法\n  - ローカル: `alice`\n  - リモート: `alice@example.social`\n- 大文字と小文字は";

    /// The reply a prompt submitted in mock mode gets: plainly a mock, whatever was asked.
    pub(crate) const MOCK_PROMPT_REPLY: &'static str = "これは決定的なモック応答です。デーモンに接続していないため、エージェントは実際には応答していません。";

    pub(crate) fn append_streaming_mock_reply(&mut self, body: &str) {
        let provider = self
            .selected_agent()
            .map(|agent| agent.provider.clone())
            .unwrap_or_else(|| "Agent".to_owned());
        self.append_selected_entry(TimelineKind::Assistant, &provider, body.to_owned(), true);
    }

    pub(crate) fn append_permission_tool_entry(&mut self, request: &PendingPermission) {
        let id = self.next_entry_id();
        if let Some(agent) = self.agent_mut(&request.workspace_id, &request.agent_id) {
            agent.timeline.push(TimelineEntry {
                id,
                kind: TimelineKind::Tool,
                title: request.tool_name.clone(),
                body: format!("Permission requested: {}", request.summary),
                time: "mock".to_owned(),
                // The mock asks to run a command, so its row reads as a shell call does.
                tool: Some(Box::new(ToolCallView {
                    call_id: request.id.clone(),
                    name: request.tool_name.clone(),
                    kind: ToolKind::Shell,
                    status: ToolStatus::Running,
                    display_name: "Shell".to_owned(),
                    summary: Some(
                        request
                            .summary
                            .strip_prefix("Run ")
                            .unwrap_or(&request.summary)
                            .to_owned(),
                    ),
                    detail: None,
                    error: None,
                    file_path: None,
                    unknown: None,
                    icon: None,
                })),
                ..TimelineEntry::default()
            });
        }
    }
}

/// The project half of a mock workspace; each mock row fills in its own identity and git data.
fn mock_workspace(project_id: &str, project_name: &str) -> Workspace {
    Workspace {
        project_id: project_id.to_owned(),
        project_name: project_name.to_owned(),
        project_root_path: format!("/workspaces/{project_name}"),
        path: format!("/workspaces/{project_name}"),
        kind: WorkspaceKind::LocalCheckout,
        git_project: true,
        git: Some(GitSummary::default()),
        ..Workspace::default()
    }
}

/// A merged mock pull request whose checks passed, as the screenshot's libesim rows show.
fn mock_pull_request(number: u64) -> PullRequestHint {
    PullRequestHint {
        number: Some(number),
        url: format!("https://github.com/example/libesim/pull/{number}"),
        state: PrState::Merged,
        draft: false,
        checks: Some(CheckSummary::Passed),
        checks_quarters: 4,
        details: Default::default(),
    }
}

fn mock_usage_window(
    id: &str,
    label: &str,
    short: &str,
    used: f64,
    summary: bool,
) -> UsageWindowView {
    UsageWindowView {
        id: id.to_owned(),
        label: label.to_owned(),
        short_label: Some(short.to_owned()),
        summary,
        used_pct: Some(used),
        tone: None,
        resets_at: Some("2026-12-15T00:00:00Z".to_owned()),
        ..Default::default()
    }
}

/// Mock usage: Claude's windows as upstream's usage source reports them, and a second source.
fn mock_usage_reports() -> Vec<UsageReportView> {
    vec![
        UsageReportView {
            id: "claude:mock".to_owned(),
            source_id: "claude".to_owned(),
            source_label: "Claude".to_owned(),
            account_label: None,
            plan_label: Some("Max".to_owned()),
            glyph: UsageGlyph::Provider("claude".into()),
            windows: vec![
                // Shaped like upstream's Claude usage source: Session and Weekly are summary
                // windows; a model-scoped weekly limit is not.
                mock_usage_window("five_hour", "Session", "5h", 31.0, true),
                mock_usage_window("weekly", "Weekly", "wk", 12.0, true),
                mock_usage_window(
                    "weekly_model_fable",
                    "Weekly \u{00b7} Fable",
                    "wk Fable",
                    0.0,
                    false,
                ),
            ],
            problem: None,
            has_error: false,
            ..Default::default()
        },
        UsageReportView {
            id: "codex:mock".to_owned(),
            source_id: "codex".to_owned(),
            source_label: "Codex".to_owned(),
            account_label: None,
            plan_label: None,
            glyph: UsageGlyph::Provider("codex".into()),
            windows: vec![mock_usage_window("weekly", "Weekly", "wk", 0.0, true)],
            problem: None,
            has_error: false,
            ..Default::default()
        },
    ]
}

/// The editors the mock header offers (upstream's common targets on macOS).
pub(crate) fn mock_editors() -> Vec<EditorTarget> {
    [
        ("vscode", "VS Code"),
        ("cursor", "Cursor"),
        ("zed", "Zed"),
        ("finder", "Finder"),
        ("terminal", "Terminal"),
    ]
    .into_iter()
    .map(|(id, label)| EditorTarget {
        icon_path: None,
        id: id.to_owned(),
        label: label.to_owned(),
    })
    .collect()
}

/// The mock reply the default scene shows: Markdown like a real Claude Code answer.
const MOCK_REPLY: &str = r#"## 原因

ブックマークの `author.acct` フィルタは src/query/bookmarks.rs でローカルのハンドルとしか比較していなかったため、リモートアカウントを指定すると条件が外れて全件が返っていました。

## 変更点

- **acct の正規化**
  - `normalize_acct()` で `@alice@example.social` と `alice@example.social` を同じ値にそろえる
  - ドメインは小文字に変換し、ローカルアカウントはドメインなしでも一致させる
- **クエリの組み立て** (`src/query/filter.rs`)
  - `author.acct` 条件を `WHERE` 句に必ず含める
- **回帰テスト**を `tests/bookmarks_filter.rs` に追加

## 確認結果

| ケース | 変更前 | 変更後 |
| --- | --- | --- |
| ローカルアカウント | 一致 | 一致 |
| リモートアカウント | 全件 | 一致 |
| 存在しないアカウント | 全件 | 0件 |

```rust
pub fn normalize_acct(acct: &str) -> String {
    let acct = acct.trim_start_matches('@');
    match acct.split_once('@') {
        Some((user, domain)) => format!("{user}@{}", domain.to_lowercase()),
        None => acct.to_owned(),
    }
}
```

`cargo test -p krile-query bookmarks` はすべて通過しています。"#;

/// A finished mock tool call of the default scene's turn.
fn mock_tool(
    id: &str,
    name: &str,
    kind: ToolKind,
    display_name: &str,
    summary: &str,
    detail: Option<&str>,
    time: &str,
) -> TimelineEntry {
    let file_path = matches!(kind, ToolKind::Read | ToolKind::Edit | ToolKind::Write)
        .then(|| summary.to_owned());
    TimelineEntry {
        id: id.to_owned(),
        kind: TimelineKind::Tool,
        title: name.to_owned(),
        body: timeline::tool_body(ToolStatus::Completed),
        time: time.to_owned(),
        timestamp: Some(format!("2026-12-11T{time}:00Z")),
        tool: Some(Box::new(ToolCallView {
            call_id: format!("call-{id}"),
            name: name.to_owned(),
            kind,
            status: ToolStatus::Completed,
            display_name: display_name.to_owned(),
            summary: Some(summary.to_owned()),
            detail: detail.map(str::to_owned),
            error: None,
            file_path,
            unknown: None,
            icon: None,
        })),
        ..TimelineEntry::default()
    }
}

/// The default scene's `agent-claude` turn: a prompt, tool work and a Markdown reply.
fn mock_claude_timeline() -> Vec<TimelineEntry> {
    let text = |id: &str, kind: TimelineKind, body: &str, timestamp: &str| TimelineEntry {
        timestamp: Some(timestamp.to_owned()),
        ..entry(id, kind, "", body, &timestamp[11..16], false)
    };
    vec![
        text(
            "entry-1",
            TimelineKind::User,
            "Krile Query のブックマークで author.acct フィルタを指定しても全件返ってきます。直してください。",
            "2026-12-11T09:12:23Z",
        ),
        text(
            "entry-1-intro",
            TimelineKind::Assistant,
            "ブックマークのクエリがどこで `author.acct` を比較しているか確認します。",
            "2026-12-11T09:12:30Z",
        ),
        text(
            "entry-1-thought",
            TimelineKind::Reasoning,
            "フィルタの条件組み立てと acct の比較方法を読む。リモートアカウントの扱いが怪しい。",
            "2026-12-11T09:12:41Z",
        ),
        mock_tool(
            "entry-1-read",
            "Read",
            ToolKind::Read,
            "Read",
            "src/query/bookmarks.rs",
            None,
            "09:13",
        ),
        mock_tool(
            "entry-1-search",
            "Grep",
            ToolKind::Search,
            "Search",
            "author.acct",
            Some("src/query/bookmarks.rs:48\nsrc/query/filter.rs:112"),
            "09:14",
        ),
        text(
            "entry-1-found",
            TimelineKind::Assistant,
            "比較がローカルのハンドルに限られていました。正規化してから比較するよう修正します。",
            "2026-12-11T09:15:02Z",
        ),
        mock_tool(
            "entry-1-edit-a",
            "Edit",
            ToolKind::Edit,
            "Edit",
            "src/query/bookmarks.rs",
            Some(
                "@@ -45,7 +45,7 @@\n-    .filter(|b| b.author.username == acct)\n+    .filter(|b| normalize_acct(&b.author.acct) == normalize_acct(acct))",
            ),
            "09:21",
        ),
        mock_tool(
            "entry-1-edit-b",
            "Edit",
            ToolKind::Edit,
            "Edit",
            "src/query/filter.rs",
            None,
            "09:26",
        ),
        mock_tool(
            "entry-1-write",
            "Write",
            ToolKind::Write,
            "Write",
            "tests/bookmarks_filter.rs",
            None,
            "09:31",
        ),
        mock_tool(
            "entry-1-test",
            "Bash",
            ToolKind::Shell,
            "Shell",
            "cargo test -p krile-query bookmarks",
            Some("running 6 tests\n......\ntest result: ok. 6 passed; 0 failed"),
            "09:40",
        ),
        text(
            "entry-2",
            TimelineKind::Assistant,
            MOCK_REPLY,
            "2026-12-11T09:42:00Z",
        ),
    ]
}

fn entry(
    id: &str,
    kind: TimelineKind,
    title: &str,
    body: &str,
    time: &str,
    streaming: bool,
) -> TimelineEntry {
    TimelineEntry {
        id: id.to_owned(),
        kind,
        title: title.to_owned(),
        body: body.to_owned(),
        time: time.to_owned(),
        streaming,
        notice: (kind == TimelineKind::System).then_some(NoticeLevel::Info),
        ..TimelineEntry::default()
    }
}

/// Selects a workspace, choosing its first agent session when one exists and
/// clearing the agent selection when the workspace has no agents. Selecting the workspace that
/// is already selected keeps its agent and active tab.
pub(crate) fn select_workspace(state: &mut State, workspace_id: &str) {
    state.history_controls.reopening = None;
    if state.workspaces.iter().any(|ws| ws.id == workspace_id) {
        state.close_remote_agent();
        state.initial_project = None;
        state.layout.explicit = true;
        state
            .workspace_tabs
            .entry(workspace_id.to_owned())
            .or_default();
        if workspace_id == state.selected_workspace {
            state.visit_workspace();
            return;
        }
        state.tab_actions = Default::default();
        state.remember_workspace_tab();
        state.compose.pending_selection = None;
        state.pending_timeline_link = None;
        state.link_menu = None;
        state.selected_workspace = workspace_id.to_owned();
        state.ensure_explorer_root();
        state.restore_workspace_tab();
        state.visit_workspace();
        state.sync_composer_owner();
        state.retain_selected_workspace_plugin_panels();
        state.notify_selected_agent();
        state.notify_plugin_workspace();
    }
}

/// Selects an agent session after verifying that it belongs to its workspace.
pub(crate) fn select_agent(state: &mut State, workspace_id: &str, agent_id: &str) {
    state.history_controls.reopening = None;
    let exists = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .is_some_and(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id));
    if exists && !state.pending_archives.contains_key(agent_id) {
        state.close_remote_agent();
        state.release_chat();
        state.attention.request_focus();
        state.initial_project = None;
        state.compose.pending_selection = None;
        state.remember_workspace_tab();
        let layout = state
            .workspace_tabs
            .entry(workspace_id.to_owned())
            .or_default();
        let owner = layout
            .panes()
            .find(|(p, _)| p.slots.iter().any(|s| s.agent_id() == Some(agent_id)))
            .map(|(p, _)| p.id)
            .unwrap_or(layout.focused_pane_id);
        if state.selected_workspace != workspace_id || owner != layout.focused_pane_id {
            state.tab_actions = Default::default();
            state.tab_drag = None;
        }
        layout.focused_pane_id = owner;
        state.closed_child_tabs.remove(agent_id);
        // An explicit history selection can open a background agent.
        let tabs = &mut layout.focused_mut().slots;
        match tabs
            .iter_mut()
            .find(|slot| slot.agent_id() == Some(agent_id))
        {
            Some(WorkspaceTabSlot::Agent(_)) => {}
            Some(pending) => *pending = WorkspaceTabSlot::Agent(agent_id.to_owned()),
            None => tabs.push(WorkspaceTabSlot::Agent(agent_id.to_owned())),
        }
        state.layout.explicit = true;
        if state.selected_workspace != workspace_id {
            state.pending_timeline_link = None;
            state.link_menu = None;
        }
        state.selected_workspace = workspace_id.to_owned();
        state.ensure_explorer_root();
        state.visit_workspace();
        state.selected_agent = agent_id.to_owned();
        state.active_tab = ActiveTab::Agent;
        state.sync_composer_owner();
        state.retain_selected_workspace_plugin_panels();
        state.notify_selected_agent();
        state.notify_plugin_workspace();
    }
}

/// Expands or collapses a timeline tool row or tool-call summary row.
pub(crate) fn toggle_timeline_row(state: &mut State, key: &str) {
    if !state.timeline_expanded.remove(key) {
        state.timeline_expanded.insert(key.to_owned());
    }
}

/// Toggles a lone tool call's row, and with it the group the call will head once a second call
/// follows it (upstream `setCallExpanded` with `standalone`), so an open call stays open then.
pub(crate) fn toggle_standalone_tool_row(state: &mut State, key: &str, group: &str) {
    if state.timeline_expanded.remove(key) {
        state.timeline_expanded.remove(group);
    } else {
        state.timeline_expanded.insert(key.to_owned());
        state.timeline_expanded.insert(group.to_owned());
    }
}

/// Sends a user interrupt to the displayed agent: the remote view's agent on its host while one
/// is shown, otherwise the selected local agent through the live bridge or as a mock action.
pub(crate) fn interrupt_selected_agent(state: &mut State) {
    if state.remote_agent.is_some() {
        interrupt_remote_agent(state);
        return;
    }
    let workspace_id = match state.chat_composer_key() {
        Some(key) => key.workspace_id,
        None => state.selected_workspace.clone(),
    };
    let selected = state
        .composer_agent()
        .map(|agent| (workspace_id, agent.id.clone(), agent.status));
    let Some((workspace_id, agent_id, status)) = selected else {
        return;
    };
    composer::withdraw_pending_sends(state, &agent_id);
    if state.compose.cancelling.contains(&agent_id) || !status.can_interrupt() {
        return;
    }
    if state.live_mode {
        if !state.is_connected() {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "中断要求を送信できませんでした").to_owned(),
                message: tr(
                    state.settings.lang(),
                    "デスクトップアプリがデーモンに接続されていません",
                )
                .to_owned(),
            });
            return;
        }
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::InterruptAgent {
                    agent_id: agent_id.clone(),
                })
                .is_ok()
        });
        if sent {
            state.compose.cancelling.insert(agent_id);
        } else {
            state.visible_error = Some(VisibleError {
                title: tr(state.settings.lang(), "中断要求を送信できませんでした").to_owned(),
                message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
            });
        }
        return;
    }
    state
        .outgoing_actions
        .push(MockOutgoingAction::InterruptRequested {
            workspace_id: workspace_id.clone(),
            agent_id: agent_id.clone(),
        });
    state.append_agent_entry(
        &workspace_id,
        &agent_id,
        TimelineKind::System,
        "System",
        "Interrupt recorded in deterministic mock state; no running agent was signaled.".to_owned(),
        false,
    );
    state.stop_streaming_entries(&workspace_id, &agent_id);
    state.finish_mock_tool_calls(&workspace_id, &agent_id, None, ToolStatus::Canceled);
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Idle);
    if state
        .pending_permission
        .as_ref()
        .is_some_and(|request| request.belongs_to(&workspace_id, &agent_id))
    {
        state.pending_permission = None;
    }
}

/// Sends an interrupt for the remote agent shown in the remote view to its host, never to a
/// local agent that happens to be selected behind the view.
fn interrupt_remote_agent(state: &mut State) {
    let Some(view) = state.remote_agent.as_ref() else {
        return;
    };
    let (server_id, agent_id) = (view.server_id.clone(), view.agent_id.clone());
    let key = (server_id.clone(), agent_id.clone());
    if state.compose.cancelling_remote.contains(&key) || !view.session.status.can_interrupt() {
        return;
    }
    if !state.live_mode {
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "中断要求を送信できませんでした").to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return;
    }
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::InterruptRemoteAgent {
                server_id: server_id.clone(),
                agent_id: agent_id.clone(),
            })
            .is_ok()
    });
    if sent {
        state.compose.cancelling_remote.insert(key);
    } else {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "中断要求を送信できませんでした").to_owned(),
            message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
        });
    }
}

fn pending_permission_for(state: &State, key: &PermissionKey) -> Option<PendingPermission> {
    if state.live_mode {
        state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == key.0)?
            .pending_permissions
            .iter()
            .find(|request| request.agent_id == key.0 && request.id == key.1)
            .cloned()
    } else {
        state
            .pending_permission
            .as_ref()
            .filter(|request| request.agent_id == key.0 && request.id == key.1)
            .cloned()
    }
}

/// Answers the visible permission request through the live bridge, or appends the answer to
/// the mock outgoing-action log and deterministic timeline outside live mode.
#[cfg(test)]
pub(crate) fn respond_to_permission(
    state: &mut State,
    key: &PermissionKey,
    button: &str,
    response: AgentPermissionResponse,
) {
    if !state
        .selected_permissions()
        .any(|r| r.agent_id == key.0 && r.id == key.1)
    {
        return;
    }
    respond_to_permission_for(state, key, button, response);
}

impl State {
    pub(crate) fn permission_draft(&self, target: &PermissionTarget) -> Option<&PermissionDraft> {
        match target {
            PermissionTarget::Local(key) => self.permission_drafts.get(key),
            PermissionTarget::Remote {
                server_id,
                agent_id,
                permission_id,
            } => self.remote_permission_drafts.get(&(
                server_id.clone(),
                agent_id.clone(),
                permission_id.clone(),
            )),
        }
    }

    pub(crate) fn permission_draft_mut(
        &mut self,
        target: &PermissionTarget,
    ) -> &mut PermissionDraft {
        match target {
            PermissionTarget::Local(key) => self.permission_drafts.entry(key.clone()).or_default(),
            PermissionTarget::Remote {
                server_id,
                agent_id,
                permission_id,
            } => self
                .remote_permission_drafts
                .entry((server_id.clone(), agent_id.clone(), permission_id.clone()))
                .or_default(),
        }
    }

    pub(crate) fn permission_busy(&self, target: &PermissionTarget) -> bool {
        match target {
            PermissionTarget::Local(key) => self.permission_responses.contains(key),
            PermissionTarget::Remote {
                server_id,
                agent_id,
                permission_id,
            } => self.remote_permission_responses.contains(&(
                server_id.clone(),
                agent_id.clone(),
                permission_id.clone(),
            )),
        }
    }

    pub(crate) fn respond_to_permission_target(
        &mut self,
        target: &PermissionTarget,
        button: &str,
        response: AgentPermissionResponse,
    ) {
        match target {
            PermissionTarget::Local(key) => {
                respond_to_permission_for(self, key, button, response);
            }
            PermissionTarget::Remote {
                server_id,
                agent_id,
                permission_id,
            } => self.respond_to_remote_permission(
                server_id,
                agent_id,
                permission_id,
                button,
                response,
            ),
        }
    }

    fn respond_to_remote_permission(
        &mut self,
        server_id: &str,
        agent_id: &str,
        permission_id: &str,
        button: &str,
        response: AgentPermissionResponse,
    ) {
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        if view.server_id != server_id || view.agent_id != agent_id {
            return;
        }
        if !view
            .pending_permissions
            .iter()
            .any(|request| request.agent_id == agent_id && request.id == permission_id)
        {
            return;
        }
        let key = (
            server_id.to_owned(),
            agent_id.to_owned(),
            permission_id.to_owned(),
        );
        if !self.live_mode {
            self.remote_permission_drafts.remove(&key);
            return;
        }
        if self.remote_permission_responses.contains(&key) {
            return;
        }
        let connected = self.is_connected();
        let lang = self.settings.lang();
        let sent = connected
            && self.bridge_commands.as_ref().is_some_and(|commands| {
                commands
                    .send(BridgeCommand::RespondRemotePermission {
                        server_id: server_id.to_owned(),
                        agent_id: agent_id.to_owned(),
                        permission_id: permission_id.to_owned(),
                        response,
                    })
                    .is_ok()
            });
        if sent {
            self.remote_permission_responses.insert(key.clone());
            let draft = self.remote_permission_drafts.entry(key).or_default();
            draft.submitted = Some(button.to_owned());
            draft.error = None;
        } else {
            let message = if connected {
                tr(lang, "デーモンブリッジを利用できません")
            } else {
                tr(lang, "デスクトップアプリがデーモンに接続されていません")
            };
            let draft = self.remote_permission_drafts.entry(key).or_default();
            draft.error = Some(message.to_owned());
        }
    }

    /// Applies the host's answer to a remote permission response. The pending card is settled
    /// by the live subscription's permission-resolved event, or by a page read on a host
    /// without a live stream.
    pub(crate) fn apply_remote_permission_responded(
        &mut self,
        server_id: String,
        agent_id: String,
        permission_id: String,
        result: Result<(), String>,
    ) {
        let key = (server_id.clone(), agent_id.clone(), permission_id.clone());
        match result {
            Ok(()) => {
                let live = self.remote_agent.as_ref().is_some_and(|view| {
                    view.live && view.server_id == server_id && view.agent_id == agent_id
                });
                if live {
                    return;
                }
                self.remote_permission_responses.remove(&key);
                self.remote_permission_drafts.remove(&key);
                if let Some(view) = self.remote_agent.as_mut()
                    && view.server_id == server_id
                    && view.agent_id == agent_id
                {
                    view.pending_permissions
                        .0
                        .retain(|request| request.id != permission_id);
                }
                self.refresh_remote_agent();
            }
            Err(message) => {
                self.remote_permission_responses.remove(&key);
                let draft = self.remote_permission_drafts.entry(key).or_default();
                draft.error = Some(message);
            }
        }
    }

    fn prune_remote_permission_state(&mut self, server_id: &str, agent_id: &str) {
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        if view.server_id != server_id || view.agent_id != agent_id {
            return;
        }
        let pending: BTreeSet<String> = view
            .pending_permissions
            .iter()
            .map(|request| request.id.clone())
            .collect();
        let stale = |(server, agent, permission): &RemotePermissionKey| {
            server.as_str() == server_id
                && agent.as_str() == agent_id
                && !pending.contains(permission)
        };
        self.remote_permission_responses.retain(|key| !stale(key));
        self.remote_permission_drafts.retain(|key, _| !stale(key));
    }
}

/// Answers `key` for the pane agent `key.0` even when another agent is selected.
pub(crate) fn respond_to_permission_for(
    state: &mut State,
    key: &PermissionKey,
    button: &str,
    response: AgentPermissionResponse,
) {
    let Some(request) = pending_permission_for(state, key) else {
        return;
    };
    if state.live_mode {
        if state.permission_responses.contains(key) {
            return;
        }
        let connected = state.is_connected();
        let draft = state.permission_drafts.entry(key.clone()).or_default();
        if !connected {
            draft.error = Some(
                tr(
                    state.settings.lang(),
                    "デスクトップアプリがデーモンに接続されていません",
                )
                .into(),
            );
        } else if state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::RespondPermission {
                    agent_id: key.0.clone(),
                    permission_id: key.1.clone(),
                    response,
                })
                .is_ok()
        }) {
            state.permission_responses.insert(key.clone());
            draft.submitted = Some(button.to_owned());
            draft.error = None;
        } else {
            draft.error =
                Some(tr(state.settings.lang(), "デーモンブリッジを利用できません").into());
        }
        return;
    }
    state.permission_drafts.remove(key);
    let approved = matches!(response, AgentPermissionResponse::Allow { .. });
    let was_waiting_for_permission = matches!(
        state.agent_status(&request.workspace_id, &request.agent_id),
        Some(AgentStatus::WaitingForPermission)
    );
    state.pending_permission = None;
    state
        .outgoing_actions
        .push(MockOutgoingAction::PermissionResponded {
            permission_id: request.id.clone(),
            approved,
        });
    let answer = if approved { "approved" } else { "denied" };
    state.append_agent_entry(
        &request.workspace_id,
        &request.agent_id,
        TimelineKind::System,
        "System",
        format!(
            "Permission {answer} for {tool_name} in deterministic mock state; no daemon received the response.",
            tool_name = request.tool_name.as_str()
        ),
        false,
    );
    // The mock call the request asked about ends with the answer.
    state.finish_mock_tool_calls(
        &request.workspace_id,
        &request.agent_id,
        Some(&request.id),
        if approved {
            ToolStatus::Completed
        } else {
            ToolStatus::Canceled
        },
    );
    if was_waiting_for_permission {
        state.set_agent_status(&request.workspace_id, &request.agent_id, AgentStatus::Idle);
    }
}

/// Selects a plugin in the settings catalog. In live mode the explicit selection also asks the
/// bridge for that plugin's bounded log tail.
pub(crate) fn select_plugin(state: &mut State, plugin_id: &str) {
    if state.plugins.iter().any(|plugin| plugin.id == plugin_id) {
        state.pending_plugin_removal = None;
        if state.plugin_listing.take().is_some() || state.selected_plugin != plugin_id {
            state.compose.plugin_media_images.clear();
        }
        state.selected_plugin = plugin_id.to_owned();
        state.plugin_page = true;
        state.plugin_page_tab = PluginPageTab::Settings;
        state.plugin_select_open = None;
        state.sync_settings_screen();
        state.request_plugin_registry_detail();
        if state.live_mode {
            state.request_plugin_logs(plugin_id);
        }
    }
}

/// Opens a registry listing's page: the installed plugin's own page once it is installed.
pub(crate) fn open_plugin_listing(state: &mut State, listing: &str) {
    if let Some(plugin) = state.listing_plugin(listing) {
        let plugin_id = plugin.id.clone();
        return select_plugin(state, &plugin_id);
    }
    state.pending_plugin_removal = None;
    state.compose.plugin_media_images.clear();
    state.plugin_listing = Some(listing.to_owned());
    state.plugin_page = true;
    state.plugin_page_tab = PluginPageTab::Overview;
    state.plugin_select_open = None;
    state.sync_settings_screen();
    state.request_plugin_registry_detail();
}

pub(crate) fn close_plugin_page(state: &mut State) {
    state.plugin_page = false;
    state.plugin_listing = None;
    state.pending_plugin_removal = None;
    state.plugin_select_open = None;
    state.compose.plugin_media_images.clear();
    state.sync_settings_screen();
}

fn send_live_plugin_action(state: &mut State, plugin_id: &str, action: PluginActionKind) {
    if state
        .plugin_actions
        .get(plugin_id)
        .is_some_and(PluginActionState::in_flight)
    {
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: action.not_sent_title(state.settings.lang()).to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return;
    }
    let plugin_id_owned = plugin_id.to_owned();
    let command = match action {
        PluginActionKind::Enable => BridgeCommand::EnablePlugin {
            plugin_id: plugin_id_owned.clone(),
        },
        PluginActionKind::Disable => BridgeCommand::DisablePlugin {
            plugin_id: plugin_id_owned.clone(),
        },
        PluginActionKind::Reload => BridgeCommand::ReloadPlugin {
            plugin_id: plugin_id_owned.clone(),
        },
        PluginActionKind::Require | PluginActionKind::Unrequire => {
            BridgeCommand::SetPluginRequired {
                plugin_id: plugin_id_owned.clone(),
                required: action == PluginActionKind::Require,
            }
        }
    };
    let sent = state
        .bridge_commands
        .as_ref()
        .is_some_and(|commands| commands.send(command).is_ok());
    if sent {
        state.plugin_actions.insert(
            plugin_id_owned,
            PluginActionState {
                action,
                status: PluginActionStatus::InFlight,
            },
        );
    } else {
        state.visible_error = Some(VisibleError {
            title: action.not_sent_title(state.settings.lang()).to_owned(),
            message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
        });
    }
}

/// Sends an enable/disable mutation through the live bridge, or toggles mock settings and records
/// the intent. Live plugin state is never mutated optimistically.
pub(crate) fn toggle_plugin(state: &mut State, plugin_id: &str) {
    let Some(currently_enabled) = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == plugin_id)
        .map(|plugin| plugin.enabled)
    else {
        return;
    };
    if state.live_mode {
        let action = if currently_enabled {
            PluginActionKind::Disable
        } else {
            PluginActionKind::Enable
        };
        send_live_plugin_action(state, plugin_id, action);
        return;
    }

    let enabled = state
        .plugins
        .iter_mut()
        .find(|plugin| plugin.id == plugin_id)
        .map(|plugin| {
            plugin.enabled = !plugin.enabled;
            plugin.enabled
        });
    if let Some(enabled) = enabled {
        state
            .outgoing_actions
            .push(MockOutgoingAction::PluginEnabledSet {
                plugin_id: plugin_id.to_owned(),
                enabled,
            });
    }
}

/// Marks the plugin as required, or no longer required.
pub(crate) fn toggle_plugin_required(state: &mut State, plugin_id: &str) {
    if let Some(plugin) = state.plugins.iter().find(|plugin| plugin.id == plugin_id) {
        let action = if plugin.required {
            PluginActionKind::Unrequire
        } else {
            PluginActionKind::Require
        };
        send_live_plugin_action(state, plugin_id, action);
    }
}

/// Sends a live reload mutation, or records a mock reload intent. No process is spawned and no
/// plugin host is reloaded by mock state.
pub(crate) fn reload_plugin(state: &mut State, plugin_id: &str) {
    if !state.plugins.iter().any(|plugin| plugin.id == plugin_id) {
        return;
    }
    if state.live_mode {
        send_live_plugin_action(state, plugin_id, PluginActionKind::Reload);
        return;
    }
    state
        .outgoing_actions
        .push(MockOutgoingAction::PluginReloadRequested {
            plugin_id: plugin_id.to_owned(),
        });
}

/// Routes one already-rendered live plugin UI event to the bridge. The revision and handler id
/// are opaque runtime-owned values; this function never executes plugin code on the UI thread.
pub(crate) fn dispatch_plugin_ui_event(
    state: &mut State,
    plugin_id: &str,
    panel_id: &str,
    revision: u64,
    handler_id: u64,
) {
    dispatch_plugin_ui_event_with_payload(state, plugin_id, panel_id, revision, handler_id, None);
}

pub(crate) fn dispatch_plugin_ui_event_with_payload(
    state: &mut State,
    plugin_id: &str,
    panel_id: &str,
    revision: u64,
    handler_id: u64,
    payload: Option<serde_json::Value>,
) -> bool {
    if !state.live_mode {
        return false;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: tr(
                state.settings.lang(),
                "プラグインの操作要求を送信できませんでした",
            )
            .to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return false;
    }
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::DispatchPluginUiEvent {
                plugin_id: plugin_id.to_owned(),
                panel_id: panel_id.to_owned(),
                revision,
                handler_id,
                payload,
            })
            .is_ok()
    });
    if !sent {
        state.visible_error = Some(VisibleError {
            title: tr(
                state.settings.lang(),
                "プラグインの操作要求を送信できませんでした",
            )
            .to_owned(),
            message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
        });
    }
    sent
}

/// Presses a live plugin composer pill: its handler runs on the plugin worker, never on the UI
/// thread.
pub(crate) fn press_plugin_composer_pill(
    state: &mut State,
    plugin_id: &str,
    pill_key: &str,
    path: &[String],
) {
    if !state.live_mode {
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: tr(
                state.settings.lang(),
                "プラグインの操作要求を送信できませんでした",
            )
            .to_owned(),
            message: tr(
                state.settings.lang(),
                "デスクトップアプリがデーモンに接続されていません",
            )
            .to_owned(),
        });
        return;
    }
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::PressPluginComposerPill {
                plugin_id: plugin_id.to_owned(),
                pill_key: pill_key.to_owned(),
                path: path.to_vec(),
            })
            .is_ok()
    });
    if !sent {
        state.visible_error = Some(VisibleError {
            title: tr(
                state.settings.lang(),
                "プラグインの操作要求を送信できませんでした",
            )
            .to_owned(),
            message: tr(state.settings.lang(), "デーモンブリッジを利用できません").to_owned(),
        });
    }
}

/// Applies the local-plugin counter transition entirely inside mock UI state. The counter panel
/// belongs to the mock counter plugin, whatever plugin Settings has selected.
pub(crate) fn increment_plugin_counter(state: &mut State) {
    if state.live_mode {
        return;
    }
    let plugin_enabled = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == MOCK_COUNTER_PLUGIN_ID)
        .is_some_and(|plugin| plugin.enabled);
    if !plugin_enabled {
        return;
    }
    let input_value = state.counter.value;
    let value = input_value + 1;
    let plugin_id = MOCK_COUNTER_PLUGIN_ID.to_owned();
    state
        .outgoing_actions
        .push(MockOutgoingAction::PluginCounterIncrementRequested {
            plugin_id,
            input_value,
        });
    state.counter.value = value;
    let handled_by = "mock UI state (no daemon RPC)".to_owned();
    state.counter.handled_by = Some(handled_by.clone());
    state
        .plugin_events
        .push(PluginEvent::CounterIncremented { value, handled_by });
}

impl State {
    /// Called during view construction, where Rune tracks changes to the root width.
    pub(crate) fn sidebar_window_width() -> f32 {
        rune::memo::layout_with("paseo-root", |r| r[2]).unwrap_or(f32::INFINITY)
    }

    /// View-only visibility. A narrow window temporarily overrides even a rename reveal.
    pub(crate) fn sidebar_visible(&self) -> bool {
        self.sidebar_visible_at(Self::sidebar_window_width())
    }

    pub(crate) fn sidebar_visible_at(&self, width: f32) -> bool {
        self.page != Page::Settings
            && ((self.sidebar_open && !self.focus_mode())
                || crate::sidebar_rows::revealed_workspace(self).is_some())
            && self.sidebar_width_at(width) > 0.0
    }

    pub(crate) fn visible_sidebar_width(&self) -> f32 {
        self.sidebar_width_at(Self::sidebar_window_width())
    }

    fn sidebar_width_at(&self, width: f32) -> f32 {
        let preferred = self.sidebar_drag_width.unwrap_or(self.sidebar_layout.width);
        crate::sidebar_layout::visible_width(preferred, width)
    }
}

/// Shows or hides the left sidebar.
pub(crate) fn toggle_sidebar(state: &mut State) {
    if !state.focus_mode() {
        state.sidebar_open = !state.sidebar_open;
    }
}

/// Opens or closes one of the shell's dropdown menus.
pub(crate) fn set_open_menu(state: &mut State, menu: Option<ShellMenu>) {
    if state.open_menu != menu {
        state.compose.picker = Default::default();
        state.compose.menu_owner = None;
        state.sidebar_menu = Default::default();
    }
    state.open_menu = menu;
}

fn manager_info(state: &State) -> Option<&ServerInfoView> {
    state
        .manager_server_info
        .as_ref()
        .or(state.server_info.as_ref())
}

/// The managing daemon's id, even while another host's session is displayed.
pub(crate) fn host_id(state: &State) -> Option<&str> {
    manager_info(state)
        .map(|info| info.server_id.as_str())
        .filter(|id| !id.trim().is_empty())
}

/// The host whose session the window displays: the selected host, or the manager.
pub(crate) fn displayed_host(state: &State) -> Option<&str> {
    state.active_host.as_deref().or_else(|| host_id(state))
}

pub(crate) fn displayed_host_id(state: &State) -> String {
    displayed_host(state).unwrap_or_default().to_owned()
}

pub(crate) fn custom_host_label<'a>(state: &'a State, id: &str) -> Option<&'a str> {
    state
        .prefs
        .get(HOST_LABELS_KEY)?
        .get(id)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn host_display_label(state: &State) -> String {
    let manager = manager_info(state);
    manager
        .map(|info| info.server_id.as_str())
        .filter(|id| !id.trim().is_empty())
        .and_then(|id| custom_host_label(state, id))
        .or_else(|| {
            manager?
                .hostname
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| match &state.connection {
            ConnectionStatus::Connected { endpoint }
            | ConnectionStatus::Connecting { endpoint } => endpoint,
            ConnectionStatus::Disconnected { .. } => tr(state.settings.lang(), "ホストオフライン"),
        })
        .to_owned()
}

/// The label of the host whose session is displayed, falling back to its id.
pub(crate) fn displayed_host_label(state: &State) -> String {
    if state.active_host.is_none() {
        return host_display_label(state);
    }
    let id = displayed_host_id(state);
    custom_host_label(state, &id)
        .map(str::to_owned)
        .or_else(|| {
            state
                .connected_hosts
                .iter()
                .find(|host| {
                    host.server_id
                        .as_option()
                        .is_some_and(|server| server == &id)
                })
                .and_then(|host| host.label.as_option().map(|label| label.trim().to_owned()))
                .filter(|label| !label.is_empty())
        })
        .or_else(|| {
            state
                .server_info
                .as_ref()?
                .hostname
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or(id)
}

/// The label of any host: the displayed one, a custom name, a connected host's label, or its id.
pub(crate) fn host_label_for(state: &State, server_id: &str) -> String {
    if server_id.is_empty() || displayed_host(state) == Some(server_id) {
        return displayed_host_label(state);
    }
    if let Some(label) = custom_host_label(state, server_id) {
        return label.to_owned();
    }
    if let Some(label) = state
        .connected_hosts
        .iter()
        .find(|host| host.server_id.as_option().is_some_and(|id| id == server_id))
        .and_then(|host| host.label.as_option().map(|label| label.trim().to_owned()))
        .filter(|label| !label.is_empty())
    {
        return label;
    }
    if host_id(state) == Some(server_id)
        && let Some(hostname) = manager_info(state)
            .and_then(|info| info.hostname.as_deref())
            .map(str::trim)
            .filter(|hostname| !hostname.is_empty())
    {
        return hostname.to_owned();
    }
    server_id.to_owned()
}

/// Whether the sidebar shows workspaces from more than one host.
pub(crate) fn multiple_hosts_visible(state: &State) -> bool {
    let displayed = displayed_host_id(state);
    let visible = crate::sidebar_layout::visible_host_filter(state);
    let shown = |server_id: &str| {
        visible
            .as_ref()
            .is_none_or(|hosts| hosts.contains(server_id))
    };
    let mut hosts = BTreeSet::new();
    let has_rows = |workspaces: &[Workspace], projects: &[ProjectInfo]| {
        workspaces.iter().any(|workspace| !workspace.background) || !projects.is_empty()
    };
    if shown(&displayed) && has_rows(&state.workspaces, &state.projects) {
        hosts.insert(displayed.clone());
    }
    for (server_id, directory) in &state.host_directories {
        if *server_id != displayed
            && directory.loaded
            && shown(server_id)
            && has_rows(&directory.workspaces, &directory.projects)
        {
            hosts.insert(server_id.clone());
        }
    }
    hosts.len() >= 2
}

/// Switches the window to the session of a connected host; the manager id or an empty id
/// returns to the manager session.
pub(crate) fn select_host(state: &mut State, server_id: &str) {
    let server_id = server_id.trim();
    let manager_id = host_id(state).map(str::to_owned);
    let target = if server_id.is_empty() || manager_id.as_deref() == Some(server_id) {
        None
    } else {
        Some(server_id.to_owned())
    };
    if target == state.active_host {
        return;
    }
    // Plugin panels close with their host too.
    if state.publish_unsaved() > 0 {
        let lang = state.settings.lang();
        state.visible_error = Some(VisibleError {
            title: tr(lang, "未保存の変更").to_owned(),
            message: tr(lang, "未保存の変更があるためホストを切り替えできません").to_owned(),
        });
        return;
    }
    // `server_info` is about to describe another host's session: keep the manager's.
    if state.active_host.is_none() && state.manager_server_info.is_none() {
        state.manager_server_info = state.server_info.clone();
    }
    // Keep the host being left in the sidebar until its directory is fetched again.
    let saving_directory = state.directory_loaded && displayed_host(state).is_some();
    if saving_directory && let Some(previous) = displayed_host(state).map(str::to_owned) {
        state.host_directories.insert(
            previous,
            HostWorkspaceDirectory {
                machine_kind: None,
                workspaces: state.workspaces.clone(),
                projects: state.projects.clone(),
                loaded: true,
            },
        );
    }
    // A switch made while another is still awaiting its directory inherits the snapshot
    // saved for the last confirmed host (#651).
    let previous_saved_directory = state
        .pending_host_switch
        .as_ref()
        .is_some_and(|pending| pending.saved_directory);
    let saved_directory = saving_directory || previous_saved_directory;
    let previous_active_host = state
        .pending_host_switch
        .as_ref()
        .map(|pending| pending.previous_active_host.clone())
        .unwrap_or_else(|| state.active_host.clone());
    let previous_selected_workspace = state
        .pending_host_switch
        .as_ref()
        .map(|pending| pending.previous_selected_workspace.clone())
        .unwrap_or_else(|| state.selected_workspace.clone());
    let previous_projects_loaded = state
        .pending_host_switch
        .as_ref()
        .map(|pending| pending.previous_projects_loaded)
        .unwrap_or(state.projects_loaded);
    let requested = target.clone().unwrap_or_default();
    state.pending_timeline_link = None;
    state.link_menu = None;
    state.active_host = target.clone();
    state.close_remote_agent();
    reset_displayed_host(state);
    if state.bridge_commands.is_some() {
        let request_id = state.next_host_switch;
        state.next_host_switch = state.next_host_switch.wrapping_add(1);
        state.pending_host_switch = Some(PendingHostSwitch {
            request_id,
            requested: server_id.to_owned(),
            target: target.clone(),
            previous_active_host,
            previous_selected_workspace,
            previous_projects_loaded,
            saved_directory,
        });
        if let Some(commands) = &state.bridge_commands {
            let _ = commands.send(BridgeCommand::SelectHost {
                server_id: requested,
                request_id,
            });
        }
    }
    state.fetch_host_workspace_directories();
}

/// Reverts an optimistic host switch when the bridge reports that the switch failed.
pub(crate) fn finish_host_switch(
    state: &mut State,
    request_id: u64,
    success: bool,
    active_host: Option<String>,
) {
    let Some(pending) = state.pending_host_switch.as_ref() else {
        return;
    };
    if pending.request_id != request_id {
        return;
    }
    let pending = state.pending_host_switch.take().unwrap();
    if success {
        return;
    }
    if state.active_host != pending.target {
        return;
    }
    // A link-initiated switch must not keep retrying the host that just failed.
    if state.pending_agent_link.as_ref().is_some_and(|link| {
        link.server_id == pending.requested
            || Some(link.server_id.as_str()) == pending.target.as_deref()
    }) {
        state.pending_agent_link = None;
    }
    if state
        .pending_host_workspace
        .as_ref()
        .is_some_and(|pending_workspace| {
            pending_workspace.server_id == pending.requested
                || Some(pending_workspace.server_id.as_str()) == pending.target.as_deref()
        })
    {
        state.pending_host_workspace = None;
    }
    // The bridge reports the host it is actually connected to. It stays on (or returns to) the
    // last host whose switch it confirmed, which can be newer than the host the UI would
    // restore when an intermediate switch was still pending (#651).
    if active_host != pending.previous_active_host {
        let saved_host = pending
            .previous_active_host
            .clone()
            .or_else(|| host_id(state).map(str::to_owned));
        state.active_host = active_host;
        state.close_remote_agent();
        // The confirmed host's own ServerInfo and directory arrive next; drop the snapshot
        // saved for the host the bridge did not stay on.
        if pending.saved_directory
            && let Some(saved_host) = saved_host
        {
            state.host_directories.remove(&saved_host);
        }
        return;
    }
    state.active_host = pending.previous_active_host;
    state.close_remote_agent();
    if !pending.saved_directory {
        return;
    }
    let previous = displayed_host_id(state);
    let Some(directory) = state.host_directories.remove(&previous) else {
        return;
    };
    state.reset_layout_restore();
    state.projects = directory.projects;
    state.projects_loaded = pending.previous_projects_loaded;
    state.replace_live_workspaces(directory.workspaces);
    if !pending.previous_selected_workspace.is_empty()
        && state
            .workspaces
            .iter()
            .any(|workspace| workspace.id == pending.previous_selected_workspace)
        && state.selected_workspace != pending.previous_selected_workspace
    {
        select_workspace(state, &pending.previous_selected_workspace);
    }
}

/// Drops the displayed host's directory and selection; the next host's directory replaces them.
fn reset_displayed_host(state: &mut State) {
    state.fail_remote_agent_request();
    state.pending_timeline_link = None;
    state.link_menu = None;
    state.pending_host_workspace = None;
    state.replace_live_workspaces(Vec::new());
    state.directory_loaded = false;
    state.projects.clear();
    state.projects_loaded = false;
    state.workspace_tabs.clear();
    state.initial_project = None;
    state.open_created_workspace = None;
    state.creating_workspace = None;
    state.pending_archives.clear();
    state.closed_child_tabs.clear();
    state.tab_parents.clear();
    state.expanded_groups.clear();
    state.sidebar_archived.clear();
    state.sidebar_archive_request = None;
    state.history = HistoryState::NotLoaded;
    state.timeline_pages.clear();
    crate::sidebar_labels::host_changed(state);
}

pub(crate) fn rename_host(state: &mut State) {
    let Some(id) = state.settings_target_server_id() else {
        return;
    };
    let label = state.host_name.text.trim();
    if label == custom_host_label(state, id).unwrap_or_default() {
        return;
    }
    let mut labels = state
        .prefs
        .get(HOST_LABELS_KEY)
        .and_then(|value| value.as_object())
        .cloned()
        .unwrap_or_default();
    if label.is_empty() {
        labels.remove(id);
    } else {
        labels.insert(id.to_owned(), label.into());
    }
    state.host_name = TextEdit::new(label);
    if labels.is_empty() {
        state.prefs.remove(HOST_LABELS_KEY);
    } else {
        state.prefs.set(HOST_LABELS_KEY, labels.into());
    }
    if state.managed_host.is_none() {
        state.notify_plugin_workspace();
    }
}

/// Whether a handshake still describes the session the window displays.
pub(crate) fn server_info_applies(state: &State, role: &ServerInfoRole) -> bool {
    match role {
        ServerInfoRole::Manager => true,
        ServerInfoRole::Routed(host) => state.active_host.as_deref() == Some(host.as_str()),
    }
}

pub(crate) fn apply_server_info(state: &mut State, info: ServerInfoView, role: ServerInfoRole) {
    let previous_displayed = displayed_host(state).map(str::to_owned);
    let manager_before = host_id(state).map(str::to_owned);
    // A handshake for a routed host that is no longer selected is stale.
    if !server_info_applies(state, &role) {
        return;
    }
    let routed = matches!(role, ServerInfoRole::Routed(_));
    let changed_host = !routed && manager_before.as_deref() != Some(info.server_id.as_str());
    // Only a handshake from the direct target can complete a local lifecycle action.
    if state.managed_host.is_none() && !routed {
        apply_daemon_handshake(state, &info, changed_host);
    }
    state.connected_hosts_loaded = false;
    if routed {
        // A routed session is carried through the manager, so the manager is still online.
        if let Some(manager) = state.manager_server_info.clone() {
            state.support.connected(&manager);
        }
        state.server_info = Some(info);
    } else {
        state.active_host = None;
        state.manager_server_info = Some(info.clone());
        state.server_info = Some(info);
    }
    let display_changed = previous_displayed.as_deref() != displayed_host(state);
    // The first manager handshake confirms the displayed host rather than switching away from
    // one; a new window's initial project target must survive until its directory arrives.
    let keep_initial_project = display_changed && previous_displayed.is_none() && !routed;
    // What was saved of this very host stays until its directory arrives.
    let saved = previous_displayed.is_none()
        && displayed_host(state).is_some_and(|host| {
            state
                .saved_directory
                .as_ref()
                .is_some_and(|saved| saved.server_id == host)
        });
    if display_changed && !saved {
        let initial_project = keep_initial_project
            .then(|| state.initial_project.take())
            .flatten();
        reset_displayed_host(state);
        if let Some(target) = initial_project {
            state.initial_project = Some(target);
        }
    }
    if display_changed || !crate::sidebar_actions::archives_supported(state) {
        state.sidebar_archived.clear();
        state.sidebar_archive_request = None;
    }
    crate::sidebar_actions::request_sidebar_archives(state);
    if changed_host {
        state.remote_settings = RemoteSettings::default();
    }
    if changed_host || !state.manager_supports("connectedHosts") {
        state.connected_hosts.clear();
        state.host_management = HostManagement::default();
        state.select_settings_host(None);
    }
    state.sync_plugin_approvals();
    if changed_host {
        state.clear_plugin_snapshots();
        state.plugin_runtime_details.clear();
        state.mounted_settings_screen = None;
        state.plugin_registry = None;
        state.plugin_categories.clear();
        state.plugins_enabled = None;
        state.plugin_descriptions.clear();
        state.client_plugins.clear();
        state.pending_plugin_removal = None;
        state.plugin_tab_chosen = false;
        state.confirm_restart = false;
        crate::sidebar_labels::host_changed(state);
        state.reset_settings_name();
        state.host_providers = None;
        state.provider_settings = ProviderSettings::default();
    }
    // A handshake can bring the features a pending restored browser tab needs (#652).
    state.retry_pending_browser_proxies();
}

fn apply_daemon_handshake(state: &mut State, info: &ServerInfoView, changed_host: bool) {
    let lang = state.settings.lang();
    if let DaemonAction::Restarting(expected) = &state.daemon_action {
        // The bridge orders the acknowledgement before reopening the manager session.
        let evidence = crate::bridge::RestartEvidence::ManagerHandshake {
            acknowledged: state.restart_deadline.take().is_some(),
        };
        match crate::bridge::restart_complete(expected, &info.server_id, evidence) {
            Ok(true) => {
                if state.restart_closes_terminals {
                    state.restart_unconfirmed = true;
                    state.restart_deadline =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                } else {
                    state.daemon_action = DaemonAction::Restarted;
                }
            }
            Ok(false) => {}
            Err(error) => state.daemon_action = DaemonAction::Error(tr(lang, error).into()),
        }
    } else if changed_host && state.daemon_action.busy() {
        state.restart_deadline = None;
        state.daemon_action =
            DaemonAction::Error(tr(lang, "再接続先のホストが異なります。").into());
    } else if let DaemonAction::AwaitingUpdateRestart(expected) = &state.daemon_action {
        state.restart_deadline = None;
        let actual = info.version.clone().unwrap_or_default();
        state.daemon_action = if expected.is_empty() || expected == &actual {
            DaemonAction::Updated(actual)
        } else {
            let observed = if actual.is_empty() {
                tr(lang, "不明")
            } else {
                &actual
            };
            DaemonAction::Error(trf(
                lang,
                "更新後のバージョンが一致しません。期待値: {0}、実際: {1}",
                &[expected, observed],
            ))
        };
    } else if changed_host {
        state.daemon_action = DaemonAction::Idle;
    }
}

pub(crate) fn supports_daemon_update(state: &State) -> bool {
    state.settings_supports("daemonSelfUpdate")
        && (state.managed_host.is_none()
            || state
                .remote_settings
                .info
                .as_ref()
                .is_some_and(|info| !info.desktop_managed && info.version_mismatch()))
}

pub(crate) fn send_host_command(state: &State, command: BridgeCommand) -> bool {
    let write = match &command {
        BridgeCommand::PatchHostProviders { server_id, .. }
        | BridgeCommand::RefreshHostProvider { server_id, .. } => Some(server_id.clone()),
        _ => None,
    };
    let sent = state.is_connected()
        && state
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok());
    if sent && let Some(server_id) = write {
        state
            .provider_generation
            .set(state.provider_generation.get() + 1);
        state.provider_writes.borrow_mut().insert(server_id, false);
    }
    sent
}

/// Asks the restarted host whether the terminals ended, once it is connected.
pub(crate) fn confirm_daemon_restart(state: &mut State) {
    if std::mem::take(&mut state.restart_unconfirmed)
        && let DaemonAction::Restarting(server_id) = &state.daemon_action
    {
        let server_id = server_id.clone();
        send_host_command(state, BridgeCommand::ConfirmRestart { server_id });
    }
}

pub(crate) fn request_daemon_restart(state: &mut State, kill_terminals: bool) {
    state.confirm_restart = false;
    let Some(server_id) = state.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    if !state.settings_online() || state.daemon_action.busy() {
        return;
    }
    state.restart_closes_terminals = kill_terminals;
    state.restart_unconfirmed = false;
    state.daemon_action = if send_host_command(
        state,
        BridgeCommand::RestartDaemon {
            kill_terminals,
            server_id: server_id.clone(),
        },
    ) {
        DaemonAction::Restarting(server_id)
    } else {
        DaemonAction::Error(tr(state.settings.lang(), "再起動リクエストの送信に失敗しました。Paseoは自動的に再接続します。ホストがオンラインになったら再試行してください。").to_owned())
    };
}

pub(crate) fn request_daemon_update(state: &mut State) {
    if !state.settings_online() || !supports_daemon_update(state) || state.daemon_action.busy() {
        return;
    }
    state.confirm_restart = false;
    let Some(server_id) = state.settings_target_server_id().map(str::to_owned) else {
        return;
    };
    state.daemon_action = if send_host_command(state, BridgeCommand::UpdateDaemon { server_id }) {
        DaemonAction::Updating(paseo_protocol::DaemonUpdatePhase::Starting)
    } else {
        DaemonAction::Error(
            tr(
                state.settings.lang(),
                "更新リクエストの送信に失敗しました。",
            )
            .to_owned(),
        )
    };
}

#[derive(Default)]
pub(crate) struct ProviderSettings {
    pub selected: Option<String>,
    pub config: Option<serde_json::Value>,
    pub error: Option<String>,
    pub busy: bool,
    pub awaiting_refresh: bool,
    pub confirm_remove: bool,
    pub model_id: TextEdit,
    pub model_label: TextEdit,
    pub adding: bool,
    pub catalog_search: TextEdit,
    pub adding_provider_id: Option<String>,
}

impl ProviderSettings {
    pub fn select(&mut self, id: Option<String>) {
        self.selected = id;
        self.adding = false;
        self.adding_provider_id = None;
        self.confirm_remove = false;
        self.model_id = TextEdit::new("");
        self.model_label = TextEdit::new("");
    }

    pub fn open_add(&mut self) {
        self.selected = None;
        self.adding = true;
        self.error = None;
        self.confirm_remove = false;
        self.adding_provider_id = None;
        self.catalog_search = TextEdit::new("");
    }

    pub fn close_add(&mut self) {
        self.adding = false;
        self.adding_provider_id = None;
        self.error = None;
    }
}

pub(crate) fn request_host_providers(state: &mut State) {
    state.provider_settings = ProviderSettings::default();
    state.provider_settings.busy = state
        .settings_target_server_id()
        .is_some_and(|id| state.provider_writes.borrow().contains_key(id));
    state.host_providers = None;
    load_host_providers(state);
}

/// Reconnects keep the editor for the current host. Host switches reset it separately.
pub(crate) fn refresh_host_providers(state: &mut State) {
    if state.provider_settings.awaiting_refresh {
        *state.provider_generation.get_mut() += 1;
    }
    if state.managed_host.is_some() {
        state.request_remote_settings(None);
    }
    load_host_providers(state);
}

pub(crate) fn fetch_host_providers(state: &State, server_id: String) -> bool {
    if let Some(read_pending) = state.provider_writes.borrow_mut().get_mut(&server_id) {
        *read_pending = true;
    }
    send_host_command(
        state,
        BridgeCommand::FetchHostProviders {
            server_id,
            generation: state.provider_generation.get(),
        },
    )
}

fn load_host_providers(state: &mut State) {
    state.host_providers = if !state.live_mode {
        state.provider_settings.config = Some(serde_json::json!({}));
        Some(Ok(vec![HostProviderView {
            id: "claude".to_owned(),
            label: "Claude".to_owned(),
            status: "ready".to_owned(),
            enabled: Some(true),
            error: None,
            model_count: 1,
            models: vec![("sonnet".into(), "Sonnet".into())],
            source: None,
            description: None,
            authentication: None,
        }]))
    } else if let Some(server_id) = state.settings_target_server_id().map(str::to_owned)
        && state.settings_online()
        && fetch_host_providers(state, server_id)
    {
        // Keep the current detail rendered until the new snapshot arrives.
        return;
    } else {
        Some(Err(
            tr(state.settings.lang(), "ホストが利用できません").to_owned()
        ))
    };
}

/// Opens the Settings page in place of the workspace shell, on its 一般 section as upstream's
/// `/settings` route redirects to `general` on desktop.
pub(crate) fn open_settings(state: &mut State) {
    state.confirm_restart = false;
    state.remote_settings.confirm_update = false;
    state.history_controls.reopening = None;
    state.open_menu = None;
    state.settings_section = SettingsSection::General;
    state.settings_list = true;
    state.page = Page::Settings;
    // The workspace view is hidden, so its remote subscription must stop too (#584).
    state.close_remote_agent();
    state.sync_settings_screen();
}

/// Shows one section of the Settings page.
pub(crate) fn select_settings_section(state: &mut State, section: SettingsSection) {
    state.confirm_restart = false;
    state.remote_settings.confirm_update = false;
    state.appearance_drafts = AppearanceDrafts::from(&state.settings);
    state.reset_settings_name();
    state.pending_plugin_removal = None;
    if matches!(
        section,
        SettingsSection::AgentProfiles | SettingsSection::Workspaces
    ) && state.settings_section != section
    {
        request_host_providers(state);
    }
    state.remote_settings.devices.confirm = None;
    state.cancel_access();
    state.remote_settings.devices.access.invite = None;
    state.close_mcp_sheet();
    // The owner may have installed one since the page was last open.
    state.remote_settings.mcp.providers = None;
    if section == SettingsSection::Devices {
        state.fetch_host_devices();
    }
    if section.uses_daemon_config()
        || (section == SettingsSection::Plugins && state.managed_host.is_some())
    {
        state.request_remote_settings(None);
    } else if section == SettingsSection::Plugins
        && state.is_connected()
        && let Some(commands) = &state.bridge_commands
    {
        state.plugin_page = false;
        let _ = commands.send(BridgeCommand::RefreshPlugins);
        state.request_plugin_update_preview();
    }
    if section == SettingsSection::Plugins {
        state.plugin_page = false;
    }
    state.shortcut_capture = None;
    state.settings_section = section;
    state.settings_list = false;
    state.fetch_host_remote_data();
    state.sync_settings_screen();
}

/// Goes back from a section to the list, in a window too narrow for both.
pub(crate) fn show_settings_list(state: &mut State) {
    state.shortcut_capture = None;
    // Its settings screen would stay mounted and keep its shortcuts.
    state.plugin_page = false;
    state.settings_list = true;
    state.sync_settings_screen();
}

/// Opens a plugin's settings screen on its plugin page (upstream `openSettings`, which
/// navigates to `buildPluginSettingsRoute(serverId, pluginId, screenId)`). The panel worker
/// runs the current host's plugins, so the page is the current host's.
pub(crate) fn open_plugin_settings(state: &mut State, plugin_id: &str, screen_id: &str) {
    state.row_menu = None;
    open_settings(state);
    state.select_settings_host(None);
    select_settings_section(state, SettingsSection::Plugins);
    state.set_plugin_tab(PluginTab::Installed);
    select_plugin(state, plugin_id);
    if state.plugin_page && state.selected_plugin == plugin_id {
        state.select_settings_screen(screen_id.to_owned());
    }
}

/// Pins the shell's palette to light or dark, or makes it follow the system again.
pub(crate) fn set_theme_preference(state: &mut State, preference: ThemePreference) {
    update_settings(state, |settings| {
        settings.theme = match preference {
            ThemePreference::System => ThemeSetting::Auto,
            ThemePreference::Light => ThemeSetting::Light,
            ThemePreference::Dark => ThemeSetting::Dark,
            ThemePreference::Variant(variant) => variant,
            ThemePreference::Plugin { .. } => ThemeSetting::Plugin,
        };
    });
}

fn sync_theme(state: &mut State) {
    state.theme_preference = match state.settings.theme {
        ThemeSetting::Auto => ThemePreference::System,
        ThemeSetting::Light => ThemePreference::Light,
        ThemeSetting::Dark => ThemePreference::Dark,
        // Without the theme the system decides, and the setting stays for when it is back.
        ThemeSetting::Plugin => match state.settings.palette {
            Some(palette) => ThemePreference::Plugin { dark: palette.dark },
            None => ThemePreference::System,
        },
        variant => ThemePreference::Variant(variant),
    };
}

pub(crate) fn update_settings(state: &mut State, f: impl FnOnce(&mut AppSettings)) {
    let mut before = state.settings.clone();
    before.sanitize();
    f(&mut state.settings);
    state.settings.sanitize();
    if state.settings != before {
        state.bridge_lang.set(state.settings.lang());
        state.prefs.set_app_settings(&state.settings);
        if state.settings.vim_keybindings != before.vim_keybindings {
            for file in state.files.values_mut() {
                file.vim = Default::default();
            }
        }
    }
    sync_theme(state);
}

pub(crate) fn apply_preference_store(state: &mut State, prefs: PreferenceStore) {
    state.settings = prefs.app_settings();
    state.bridge_lang.set(state.settings.lang());
    state.sidebar_layout = prefs.sidebar_layout();
    state.sidebar_order = prefs.sidebar_order();
    state.appearance_drafts = AppearanceDrafts::from(&state.settings);
    state.reviews.drafts = prefs.review_drafts();
    state.prefs = prefs;
    sync_theme(state);
}

/// Applies what another window changed in the preferences.
pub(crate) fn sync_preferences(state: &mut State) -> bool {
    use crate::preferences::{
        APP_SETTINGS_KEY, REVIEW_DRAFTS_KEY, SIDEBAR_ORDER_KEY, SIDEBAR_VIEW_KEY,
    };
    let changed = state.prefs.sync();
    if changed.contains(APP_SETTINGS_KEY) {
        state.settings = state.prefs.app_settings();
        state.bridge_lang.set(state.settings.lang());
        state.appearance_drafts = AppearanceDrafts::from(&state.settings);
        sync_theme(state);
    }
    if changed.contains(SIDEBAR_VIEW_KEY) {
        // Each window keeps its own filters, width and closed sections.
        let saved = state.prefs.sidebar_layout();
        state.sidebar_layout.grouping = saved.grouping;
        state.sidebar_layout.sort = saved.sort;
        state.sidebar_layout.show_background = saved.show_background;
    }
    if changed.contains(SIDEBAR_ORDER_KEY) {
        state.sidebar_order = state.prefs.sidebar_order();
    }
    if changed.contains(REVIEW_DRAFTS_KEY) {
        state.reviews.drafts = state.prefs.review_drafts();
    }
    !changed.is_empty()
}

/// Returns from Settings to the workspace that was open.
pub(crate) fn close_settings(state: &mut State) {
    state.shortcut_capture = None;
    state.host_management.picker_open = false;
    if !state.host_management.pending {
        state.host_management.close_dialog();
    }
    state.pending_plugin_removal = None;
    state.confirm_restart = false;
    state.remote_settings.confirm_update = false;
    state.history_controls.reopening = None;
    state.page = Page::Workspace;
    state.sync_settings_screen();
}

pub(crate) fn open_workspace_tab(state: &mut State, tab: WorkspaceTab) {
    state.history_controls.reopening = None;
    state.open_menu = None;
    let form = matches!(tab, WorkspaceTab::NewWorkspace { .. });
    if state.selected_workspace().is_none() && !form {
        return;
    }
    let layout = state
        .workspace_tabs
        .entry(state.selected_workspace.clone())
        .or_default();
    let slot = WorkspaceTabSlot::Other(tab.clone());
    let owner = layout
        .panes()
        .find(|(p, _)| p.slots.contains(&slot))
        .map(|(p, _)| p.id);
    if let Some(id) = owner {
        state.focus_pane(id);
    } else {
        layout.focused_mut().slots.push(slot);
    }
    state.compose.pending_selection = None;
    state.layout.dirty = true;
    state.active_tab = ActiveTab::Other(tab);
    state.sync_composer_owner();
}

impl State {
    pub(crate) fn open_browser_tab(&mut self, url: Option<String>) {
        if self.selected_workspace().is_none() {
            self.open_menu = None;
            return;
        }
        let host = self.browser_tab_host();
        let _ = self.ensure_browser_proxy_for_host(&host);
        self.insert_browser_tab_on_host(self.selected_workspace.clone(), host, url);
    }

    /// Opens a tab attached to `server_id` in the selected workspace, as a link on that host did.
    pub(crate) fn open_browser_tab_for_host(
        &mut self,
        server_id: &str,
        url: Option<String>,
    ) -> bool {
        if self.selected_workspace().is_none() {
            self.open_menu = None;
            return false;
        }
        let host = self.resolve_browser_host(server_id);
        self.insert_browser_tab_on_host(self.selected_workspace.clone(), host, url);
        // The new tab is the active workspace tab; leave the remote agent view, or the plugin's
        // page, so it shows.
        self.close_remote_agent();
        self.page = Page::Workspace;
        true
    }

    fn new_browser_tab(&mut self, workspace: &str, server_id: &str, url: Option<String>) -> String {
        let browser_id = paseo_client::new_request_id();
        self.browsers.insert(
            browser_id.clone(),
            crate::browser::BrowserState::new(workspace, server_id, url),
        );
        browser_id
    }

    pub(crate) fn commit_browser_address(&mut self, id: &str) {
        if let Some(browser) = self.browsers.get_mut(id)
            && browser.commit_in(self.settings.lang())
        {
            if self.browser_webview_available {
                browser.webview_error = self
                    .browser_tabs
                    .borrow_mut()
                    .commit_address(id, &browser.url)
                    .err();
            }
            self.layout.dirty = true;
        }
    }

    pub(crate) fn launch_browser(&mut self, id: &str) {
        if let Some(browser) = self.browsers.get_mut(id)
            && let Err(error) = crate::editors::open_browser_url(self.settings.lang(), &browser.url)
        {
            browser.error = Some(error);
        }
    }
}

/// Opens a draft "new agent" tab in the selected workspace and activates it.
pub(crate) fn open_new_agent_tab(state: &mut State) {
    open_draft_tab(state, None);
}

pub(crate) fn open_draft_tab(state: &mut State, draft: Option<composer::DraftConfig>) {
    let form = draft
        .as_ref()
        .and_then(|draft| draft.fork.as_ref())
        .is_some_and(|setup| setup.new_workspace.is_some());
    if state.selected_workspace().is_none() && !form {
        state.open_menu = None;
        return;
    }
    let id = state.next_draft_id;
    state.next_draft_id += 1;
    let key = ComposerDraftKey::draft_tab(&state.selected_workspace, id);
    if let Some(draft) = draft {
        state.compose.drafts.insert(key.clone(), draft);
    }
    open_workspace_tab(state, state.compose.draft_tab(&key, id));
}

/// Validate the action before navigating. Only an agent registration keeps the action's agent.
pub(crate) fn open_requested_panel(
    state: &mut State,
    plugin_id: &str,
    panel_id: &str,
    workspace_id: Option<&str>,
    agent_id: Option<&str>,
    agent_panel: bool,
    location: &str,
) {
    if host_id(state).is_some() && !state.plugin_allowed(plugin_id) {
        return;
    }
    // The legacy command helper implicitly operates on the selected workspace.
    let workspace_id = workspace_id.unwrap_or(&state.selected_workspace);
    let Some(workspace) = state.workspaces.iter().find(|ws| ws.id == workspace_id) else {
        eprintln!(
            "Ignoring openPanel for {plugin_id}/{panel_id}: Plugin panel context is unavailable"
        );
        return;
    };
    if agent_id.is_some_and(|id| !workspace.agents.iter().any(|agent| agent.id == id))
        || (agent_panel && agent_id.is_none())
    {
        eprintln!(
            "Ignoring openPanel for {plugin_id}/{panel_id}: Plugin panel context is unavailable"
        );
        return;
    }
    let target = workspace.id.clone();
    let agent_id = agent_id.filter(|_| agent_panel).map(str::to_owned);
    state.page = Page::Workspace;
    state.sync_settings_screen();
    select_workspace(state, &target);
    if location == "explorer" {
        state.explorer_open = true;
        state.select_explorer_tab(crate::explorer::ExplorerTab::Plugin {
            plugin_id: plugin_id.into(),
            panel_id: panel_id.into(),
            agent_id,
        });
    } else {
        open_targeted_panel_tab(state, plugin_id, panel_id, agent_id);
    }
}

pub(crate) fn open_plugin_panel_tab(state: &mut State, plugin_id: &str, panel_id: &str) {
    open_targeted_panel_tab(state, plugin_id, panel_id, None);
}

fn open_targeted_panel_tab(
    state: &mut State,
    plugin_id: &str,
    panel_id: &str,
    agent_id: Option<String>,
) {
    open_workspace_tab(
        state,
        WorkspaceTab::PluginPanel {
            plugin_id: plugin_id.to_owned(),
            panel_id: panel_id.to_owned(),
            agent_id,
        },
    );
    state.notify_plugin_workspace();
}

/// Activates one of the selected workspace's non-agent tabs.
pub(crate) fn select_workspace_tab(state: &mut State, tab: &WorkspaceTab) {
    state.history_controls.reopening = None;
    if state
        .selected_workspace_tabs()
        .contains(&WorkspaceTabSlot::Other(tab.clone()))
    {
        state.compose.pending_selection = None;
        state.layout.dirty = true;
        state.active_tab = ActiveTab::Other(tab.clone());
        state.sync_composer_owner();
    }
}

/// Closes one of the selected workspace's non-agent tabs; closing the active one moves to the
/// tab it was opened from, or to its neighbor.
pub(crate) fn close_workspace_tab(state: &mut State, tab: &WorkspaceTab) {
    if let WorkspaceTab::File { path } = tab
        && state.file_tab(path).is_some_and(file_tab::Model::unsaved)
    {
        state.request_file_discard(path);
        return;
    }
    if state.modified_plugin_panel(tab).is_some() {
        crate::tab_menu::close(state, WorkspaceTabSlot::Other(tab.clone()));
        return;
    }
    finish_workspace_tab_close(state, tab);
}

pub(crate) fn finish_workspace_tab_close(state: &mut State, tab: &WorkspaceTab) {
    crate::tab_menu::finish_close(state, vec![WorkspaceTabSlot::Other(tab.clone())], false);
}

/// Drops the tab. `tab_menu::finish_close` selects its successor.
pub(crate) fn remove_workspace_tab(state: &mut State, tab: &WorkspaceTab) {
    let Some(layout) = state.workspace_tabs.get_mut(&state.selected_workspace) else {
        return;
    };
    let pane_id = layout.focused_pane_id;
    let tabs = &mut layout.focused_mut().slots;
    let Some(index) = tabs
        .iter()
        .position(|open| matches!(open, WorkspaceTabSlot::Other(other) if other == tab))
    else {
        return;
    };
    state.layout.dirty = true;
    tabs.remove(index);
    if let WorkspaceTab::ArchivedAgent { agent_id } = tab {
        state.history_controls.archived_reads.remove(agent_id);
        state.history_controls.archived_tabs.remove(agent_id);
    }
    if let WorkspaceTab::File { path } = tab
        && let Some(file) = state
            .files
            .remove(&(state.selected_workspace.clone(), path.clone()))
    {
        file.close(state.bridge_commands.as_ref());
    }
    if state.active_tab == ActiveTab::Other(tab.clone()) {
        state.active_tab = match tabs[..index].last() {
            Some(WorkspaceTabSlot::Other(other)) => ActiveTab::Other(other.clone()),
            _ => ActiveTab::Agent,
        };
    }
    if tabs.is_empty() && layout.remove_pane(pane_id).is_some() {
        let workspace = state.selected_workspace.clone();
        state.forget_pane_toolbar_density(&workspace, pane_id);
        state.pane_changed();
    }
    state.publish_unsaved();
    state.sync_composer_owner();
    if matches!(tab, WorkspaceTab::PluginPanel { .. }) {
        state.notify_plugin_workspace();
    }
    if let WorkspaceTab::Browser { browser_id } = tab {
        state.remove_browser(browser_id);
    }
    // A closed draft's composer is never shown again (draft ids are not reused): its text,
    // attachments and choices go with it, unless its agent is being created from them. Such a
    // creation is marked: its agent is not selected once created, and should it fail the tab
    // opens again with the draft (`composer::agent_create_failed`).
    if let WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id } = tab {
        let key = ComposerDraftKey::draft_tab(&state.selected_workspace, *id);
        if let Some(creation) = state.compose.creating.get_mut(&key) {
            creation.tab_closed = true;
        } else {
            state.clear_composer_draft(&key);
            state.compose.forget_draft(&key);
        }
    }
}

/// Dismisses the visible recoverable error banner.
pub(crate) fn dismiss_error(state: &mut State) {
    state.visible_error = None;
}

/// The deterministic permission request used by the pending-permission scene and tests.
pub(crate) fn sample_permission(state: &State) -> PendingPermission {
    PendingPermission {
        id: "perm-001".to_owned(),
        kind: PermissionRequestKind::Tool,
        actions: vec![],
        input: BTreeMap::new(),
        plan: None,
        preview: None,
        workspace_id: state.selected_workspace.clone(),
        agent_id: state.selected_agent.clone(),
        tool_name: "Bash".to_owned(),
        summary: "Run cargo test -p paseo-desktop".to_owned(),
        detail: "The mock agent requests permission to run the desktop crate's test suite. Approving or denying only records UI intent.".to_owned(),
    }
}

#[test]
fn split_timeline_selection_tracks_visible_tabs_and_focus() {
    let mut state = State::default();
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.live_mode = true;
    let selection = || {
        received
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::ViewAgents(viewed) => Some(viewed),
                _ => None,
            })
            .expect("split timeline selection")
    };
    let a = state.selected_agent.clone();
    assert!(state.split_pane(PaneDirection::Right));
    assert_eq!(
        selection(),
        ViewedAgents {
            focused: None,
            visible: BTreeSet::from([a.clone()])
        }
    );
    assert!(state.focus_adjacent_pane(PaneDirection::Left));
    assert_eq!(selection().focused, Some(a.clone()));
    assert!(state.move_active_tab_to_adjacent_pane(PaneDirection::Right));
    let both = BTreeSet::from([a.clone(), "agent-review".to_owned()]);
    assert_eq!(
        selection(),
        ViewedAgents {
            focused: Some(a.clone()),
            visible: both.clone()
        }
    );
    assert!(state.focus_adjacent_pane(PaneDirection::Left));
    assert_eq!(
        selection(),
        ViewedAgents {
            focused: Some("agent-review".into()),
            visible: both
        }
    );
    open_new_agent_tab(&mut state);
    assert_eq!(
        selection(),
        ViewedAgents {
            focused: None,
            visible: BTreeSet::from([a.clone()])
        }
    );
    assert!(state.close_pane());
    let mut rt = rune::Runtime::new(
        state,
        crate::spec().view,
        (1280., 800.),
        rune::Env::default(),
    );
    rt.frame(0.);
    rt.click("tab-archive");
    assert_eq!(
        rt.state
            .selected_workspace_layout()
            .unwrap()
            .panes()
            .count(),
        1
    );
    assert!(
        received
            .try_iter()
            .any(|cmd| matches!(cmd, BridgeCommand::SelectAgent { agent_id } if agent_id == a))
    );
}

#[cfg(test)]
mod host_tests {
    use super::*;

    #[test]
    fn host_display_label_and_rename_preserve_other_hosts() {
        let mut state = State::default();
        assert_eq!(host_display_label(&state), "local mock endpoint");
        state.host_name = TextEdit::new("unknown");
        rename_host(&mut state);
        assert!(state.prefs.get(HOST_LABELS_KEY).is_none());

        state
            .prefs
            .set(HOST_LABELS_KEY, serde_json::json!({"other": "別のホスト"}));
        let mut info = ServerInfoView {
            server_id: "id".into(),
            ..Default::default()
        };
        apply_server_info(&mut state, info.clone(), ServerInfoRole::Manager);
        assert_eq!(host_display_label(&state), "local mock endpoint");
        info.hostname = Some("machine".into());
        apply_server_info(&mut state, info, ServerInfoRole::Manager);
        assert_eq!(host_display_label(&state), "machine");

        state.host_name = TextEdit::new("  マイホスト  ");
        rename_host(&mut state);
        assert_eq!(host_display_label(&state), "マイホスト");
        assert_eq!(
            state.prefs.get(HOST_LABELS_KEY).unwrap()["id"],
            "マイホスト"
        );
        state.host_name = TextEdit::new("  ");
        rename_host(&mut state);
        assert_eq!(host_display_label(&state), "machine");
        assert_eq!(
            state.prefs.get(HOST_LABELS_KEY),
            Some(&serde_json::json!({"other": "別のホスト"}))
        );
    }

    #[test]
    fn host_providers_mock_and_live_request() {
        let mut state = State::default();
        request_host_providers(&mut state);
        let providers = state.host_providers.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "claude");

        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        state.live_mode = true;
        state.server_info = Some(ServerInfoView {
            server_id: "test".into(),
            ..Default::default()
        });
        request_host_providers(&mut state);
        assert!(state.host_providers.is_none());
        assert_eq!(
            received.try_recv().unwrap(),
            BridgeCommand::FetchHostProviders {
                generation: 0,
                server_id: "test".into()
            }
        );
    }
}
