//! Deterministic mock UI state for the native desktop MVP.
//!
//! These types deliberately describe only what the Rune UI owns. They are not daemon
//! wire types, Boa/plugin runtime objects, process state, or a claim that any action
//! has left the process. The `outgoing_actions` and `plugin_events` vectors are the
//! explicit mock boundary that later daemon integration can replace.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, Sender};

use paseo_plugin_ui::{
    CommandCenterItemContribution, ComposerPillContribution, NeutralUiTree, PluginUiDiagnostic,
};
use rune::{TextEdit, Tx};

use crate::bridge::{BridgeCommand, BridgeEvent};

/// Daemon connectivity as the shell should present it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected { endpoint: String },
    Connecting { endpoint: String },
    Disconnected { reason: String },
}

impl ConnectionStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Connected { endpoint } => format!("Connected · {endpoint}"),
            Self::Connecting { endpoint } => format!("Connecting · {endpoint}"),
            Self::Disconnected { reason } => format!("Disconnected · {reason}"),
        }
    }
}

/// High-level agent session activity shown by navigation and session controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Idle,
    Streaming,
    WaitingForPermission,
    Error,
}

impl AgentStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Streaming => "Streaming",
            Self::WaitingForPermission => "Permission needed",
            Self::Error => "Error",
        }
    }
}

/// The speaker/source of one timeline row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineKind {
    User,
    Assistant,
    System,
    Tool,
}

/// A deterministic timeline entry. `streaming` is UI state only; there is no timer or
/// live producer advancing it in this MVP shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub id: String,
    pub kind: TimelineKind,
    pub title: String,
    pub body: String,
    pub time: String,
    pub streaming: bool,
}

/// A mock agent session in a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSession {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub status: AgentStatus,
    pub timeline: Vec<TimelineEntry>,
    pub pending_permissions: Vec<PermissionRequest>,
}

/// A workspace and its agent sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub path: String,
    pub agents: Vec<AgentSession>,
}

/// Permission data needed by the approve/deny UI.
#[derive(Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: String,
}

impl std::fmt::Debug for PermissionRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PermissionRequest")
            .field("id", &self.id)
            .field("workspace_id", &self.workspace_id)
            .field("agent_id", &self.agent_id)
            .field("tool_name", &self.tool_name)
            .field("summary", &"<redacted>")
            .field("detail", &"<redacted>")
            .finish()
    }
}

impl PermissionRequest {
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
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Disabled => "Disabled",
            Self::Failed => "Failed",
        }
    }
}

/// Catalog/settings metadata for one installed plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInstallation {
    pub id: String,
    pub title: String,
    pub version: String,
    pub source: String,
    pub enabled: bool,
    pub status: PluginStatus,
    pub directory: String,
    pub error: Option<String>,
}

/// A plugin mutation explicitly requested by the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginActionKind {
    Enable,
    Disable,
    Reload,
}

impl PluginActionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Enable => "Enable",
            Self::Disable => "Disable",
            Self::Reload => "Reload",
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
    pub plugin_id: String,
    pub panel_id: String,
    /// Workspace whose render input produced `tree`/`error`. The UI shows and dispatches only
    /// panels whose workspace matches the current selection.
    pub workspace_id: String,
    pub title: String,
    pub tree: Option<NeutralUiTree>,
    pub error: Option<String>,
}

/// Latest owned projection for one live plugin client runtime.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginRuntimeSnapshot {
    pub plugin_id: String,
    pub error: Option<String>,
    pub last_shutdown_cleanup_invoked: bool,
    pub panels: Vec<PluginWorkspacePanelSnapshot>,
    pub diagnostics: Vec<PluginUiDiagnostic>,
    pub command_center_items: Vec<CommandCenterItemContribution>,
    pub composer_pills: Vec<ComposerPillContribution>,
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
}

/// Deterministic plugin panel events. `handled_by` names the mock explicitly so the
/// UI cannot be mistaken for a successful daemon RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginEvent {
    CounterIncremented { value: u32, handled_by: String },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ComposerDraftKey {
    workspace_id: String,
    agent_id: String,
}

impl ComposerDraftKey {
    fn new(workspace_id: &str, agent_id: &str) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            agent_id: agent_id.to_owned(),
        }
    }
}

/// Complete native UI state for the deterministic desktop MVP.
pub struct State {
    pub connection: ConnectionStatus,
    pub workspaces: Vec<Workspace>,
    pub selected_workspace: String,
    pub selected_agent: String,
    pub composer: TextEdit,
    composer_drafts: BTreeMap<ComposerDraftKey, String>,
    composer_owner: Option<ComposerDraftKey>,
    pub pending_permission: Option<PermissionRequest>,
    pub plugins: Vec<PluginInstallation>,
    pub selected_plugin: String,
    pub plugin_actions: BTreeMap<String, PluginActionState>,
    pub plugin_logs: BTreeMap<String, Vec<PluginLogEntry>>,
    pub plugin_log_states: BTreeMap<String, PluginLogRequestState>,
    pub plugin_runtime_snapshots: Vec<PluginRuntimeSnapshot>,
    pub counter: PluginCounterState,
    pub visible_error: Option<VisibleError>,
    pub outgoing_actions: Vec<MockOutgoingAction>,
    pub plugin_events: Vec<PluginEvent>,
    /// Whether workspace/agent data comes from the live daemon bridge rather than mock state.
    pub live_mode: bool,
    /// UI → bridge command channel required by the live desktop bridge.
    pub(crate) bridge_commands: Option<Sender<BridgeCommand>>,
    pub(crate) bridge_events: Option<Receiver<BridgeEvent>>,
    pub(crate) bridge_done: Option<Receiver<()>>,
    next_timeline_seq: u32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            connection: ConnectionStatus::Connected {
                endpoint: "local mock endpoint".to_owned(),
            },
            workspaces: vec![
                Workspace {
                    id: "ws-paseo".to_owned(),
                    name: "paseo-rs".to_owned(),
                    path: "/workspaces/paseo-rs".to_owned(),
                    agents: vec![
                        AgentSession {
                            id: "agent-claude".to_owned(),
                            title: "Native shell MVP".to_owned(),
                            provider: "Claude Code".to_owned(),
                            status: AgentStatus::Idle,
                            pending_permissions: Vec::new(),
                            timeline: vec![
                                entry(
                                    "entry-1",
                                    TimelineKind::User,
                                    "You",
                                    "Implement the Rune desktop MVP screens with deterministic mock state.",
                                    "09:41",
                                    false,
                                ),
                                entry(
                                    "entry-2",
                                    TimelineKind::Assistant,
                                    "Claude Code",
                                    "I mapped the shell into workspace navigation, an agent timeline, a composer, permission controls, and plugin surfaces.",
                                    "09:42",
                                    false,
                                ),
                                entry(
                                    "entry-3",
                                    TimelineKind::System,
                                    "System",
                                    "Mock state only: no daemon process, agent subprocess, Boa runtime, or plugin subprocess is attached.",
                                    "09:42",
                                    false,
                                ),
                            ],
                        },
                        AgentSession {
                            id: "agent-review".to_owned(),
                            title: "Headless regression review".to_owned(),
                            provider: "Codex".to_owned(),
                            status: AgentStatus::Idle,
                            pending_permissions: Vec::new(),
                            timeline: vec![entry(
                                "entry-4",
                                TimelineKind::Assistant,
                                "Codex",
                                "Review output will appear here after the headless runtime checks are wired.",
                                "09:36",
                                false,
                            )],
                        },
                    ],
                },
                Workspace {
                    id: "ws-plugins".to_owned(),
                    name: "plugin-examples".to_owned(),
                    path: "tests/fixtures/upstream/plugin-examples".to_owned(),
                    agents: vec![AgentSession {
                        id: "agent-counter".to_owned(),
                        title: "Counter panel probe".to_owned(),
                        provider: "Claude Code".to_owned(),
                        status: AgentStatus::Idle,
                        pending_permissions: Vec::new(),
                        timeline: vec![entry(
                            "entry-5",
                            TimelineKind::System,
                            "System",
                            "This workspace exists so navigation selection is testable without a daemon.",
                            "09:30",
                            false,
                        )],
                    }],
                },
            ],
            selected_workspace: "ws-paseo".to_owned(),
            selected_agent: "agent-claude".to_owned(),
            composer: TextEdit::new(""),
            composer_drafts: BTreeMap::new(),
            composer_owner: Some(ComposerDraftKey::new("ws-paseo", "agent-claude")),
            pending_permission: None,
            plugins: vec![PluginInstallation {
                id: "local-example".to_owned(),
                title: "Local example".to_owned(),
                version: "0.1.0".to_owned(),
                source: "plugin-examples/local-plugin".to_owned(),
                enabled: true,
                status: PluginStatus::Running,
                directory: "plugin-examples/local-plugin".to_owned(),
                error: None,
            }],
            selected_plugin: "local-example".to_owned(),
            plugin_actions: BTreeMap::new(),
            plugin_logs: BTreeMap::new(),
            plugin_log_states: BTreeMap::new(),
            plugin_runtime_snapshots: Vec::new(),
            counter: PluginCounterState {
                value: 0,
                handled_by: None,
            },
            visible_error: None,
            outgoing_actions: Vec::new(),
            plugin_events: Vec::new(),
            live_mode: false,
            bridge_commands: None,
            bridge_events: None,
            bridge_done: None,
            next_timeline_seq: 6,
        }
    }
}

impl State {
    pub fn is_connected(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
    }

    /// Clears deterministic mock session data before the first live daemon projection arrives.
    pub(crate) fn enter_live_mode(&mut self) {
        self.live_mode = true;
        self.connection = ConnectionStatus::Connecting {
            endpoint: "local daemon".to_owned(),
        };
        self.workspaces.clear();
        self.selected_workspace.clear();
        self.selected_agent.clear();
        self.composer.clear();
        self.composer_drafts.clear();
        self.composer_owner = None;
        self.pending_permission = None;
        self.plugins.clear();
        self.selected_plugin.clear();
        self.plugin_actions.clear();
        self.plugin_logs.clear();
        self.plugin_log_states.clear();
        self.plugin_runtime_snapshots.clear();
        self.counter = PluginCounterState {
            value: 0,
            handled_by: None,
        };
        self.visible_error = None;
        self.outgoing_actions.clear();
        self.plugin_events.clear();
        self.next_timeline_seq = 1;
    }

    /// Sends the current agent selection to the bridge when live mode is active.
    pub(crate) fn notify_selected_agent(&self) {
        if !self.live_mode {
            return;
        }
        let agent_id = self
            .selected_agent()
            .map(|agent| agent.id.clone())
            .filter(|agent_id| !agent_id.is_empty());
        if let (Some(commands), Some(agent_id)) = (&self.bridge_commands, agent_id) {
            let _ = commands.send(BridgeCommand::SelectAgent { agent_id });
        }
    }

    /// Sends the selected workspace identity used as plugin-panel render input. This carries
    /// only owned identifiers and is safe to drop while disconnected; connection and directory
    /// events re-send it.
    pub(crate) fn notify_plugin_workspace(&self) {
        if !self.live_mode || self.selected_workspace.is_empty() {
            return;
        }
        let Some(workspace) = self.selected_workspace() else {
            return;
        };
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::PluginWorkspaceInput {
                workspace_id: workspace.id.clone(),
                workspace_name: workspace.name.clone(),
            });
        }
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
                    message: "The daemon bridge is not available".to_owned(),
                },
            );
        }
    }

    /// Replaces the live plugin settings projection, preserves compatible per-plugin UI state,
    /// and starts the initial log read for the implicitly selected plugin.
    pub(crate) fn replace_live_plugins(&mut self, plugins: Vec<PluginInstallation>) {
        if !self.live_mode {
            return;
        }
        self.plugins = plugins;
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
        let plugin_ids = self
            .plugins
            .iter()
            .map(|plugin| plugin.id.clone())
            .collect::<BTreeSet<_>>();
        self.plugin_actions
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));
        self.plugin_logs
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));
        self.plugin_log_states
            .retain(|plugin_id, _| plugin_ids.contains(plugin_id));

        if !self.selected_plugin.is_empty()
            && (selection_changed
                || (!self.plugin_logs.contains_key(&self.selected_plugin)
                    && !self.plugin_log_states.contains_key(&self.selected_plugin)))
        {
            let plugin_id = self.selected_plugin.clone();
            self.request_plugin_logs(&plugin_id);
        }
    }

    /// Replaces the owned live plugin panel/runtime projection. Runtime data is already UI-safe
    /// when it arrives here; this method performs no plugin or daemon work.
    pub(crate) fn replace_plugin_runtime_snapshots(
        &mut self,
        snapshots: Vec<PluginRuntimeSnapshot>,
    ) {
        if self.live_mode {
            self.plugin_runtime_snapshots = snapshots;
            self.retain_selected_workspace_plugin_panels();
        }
    }

    /// Drops plugin panels rendered for a workspace other than the current selection, so a
    /// queued or stale snapshot can never show (or accept presses on) another workspace's tree.
    fn retain_selected_workspace_plugin_panels(&mut self) {
        let selected = self.selected_workspace.as_str();
        for plugin in &mut self.plugin_runtime_snapshots {
            plugin.panels.retain(|panel| panel.workspace_id == selected);
        }
    }

    /// Marks unacknowledged plugin mutations and log reads as failed when the daemon connection
    /// drops. The refreshed list remains authoritative for the plugin's actual enablement state.
    pub(crate) fn fail_in_flight_plugin_requests(&mut self, message: &str) {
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

    /// Replaces the live directory projection while retaining already-received timeline rows for
    /// agents that survive the replacement. Returns whether the selected agent changed.
    pub(crate) fn replace_live_workspaces(&mut self, mut workspaces: Vec<Workspace>) -> bool {
        for workspace in &mut workspaces {
            let Some(existing_workspace) = self
                .workspaces
                .iter()
                .find(|existing| existing.id == workspace.id)
            else {
                continue;
            };
            for agent in &mut workspace.agents {
                if let Some(existing_agent) = existing_workspace
                    .agents
                    .iter()
                    .find(|existing| existing.id == agent.id)
                {
                    agent.timeline = existing_agent.timeline.clone();
                }
            }
        }

        self.workspaces = workspaces;
        let selection_valid = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == self.selected_workspace)
            .is_some_and(|workspace| {
                workspace
                    .agents
                    .iter()
                    .any(|agent| agent.id == self.selected_agent)
            });
        if !selection_valid {
            if let Some(workspace) = self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == self.selected_workspace)
                .or_else(|| self.workspaces.first())
            {
                self.selected_workspace = workspace.id.clone();
                self.selected_agent = workspace
                    .agents
                    .first()
                    .map(|agent| agent.id.clone())
                    .unwrap_or_default();
            } else {
                self.selected_workspace.clear();
                self.selected_agent.clear();
            }
        }
        let changed = !self.selected_agent.is_empty()
            && self
                .composer_owner
                .as_ref()
                .is_none_or(|owner| owner.agent_id != self.selected_agent);
        self.sync_composer_owner();
        self.retain_selected_workspace_plugin_panels();
        changed
    }

    /// Merges bridge-produced historical rows before any live rows already present. Duplicate
    /// rows are ignored by their stable daemon epoch/sequence-derived ids.
    pub(crate) fn merge_live_agent_history(
        &mut self,
        agent_id: &str,
        entries: Vec<TimelineEntry>,
    ) -> bool {
        let mut found = false;
        'workspaces: for workspace in &mut self.workspaces {
            for agent in &mut workspace.agents {
                if agent.id == agent_id {
                    let mut merged = Vec::with_capacity(entries.len() + agent.timeline.len());
                    for entry in entries {
                        if !agent
                            .timeline
                            .iter()
                            .any(|existing| existing.id == entry.id)
                            && !merged
                                .iter()
                                .any(|existing: &TimelineEntry| existing.id == entry.id)
                        {
                            merged.push(entry);
                        }
                    }
                    merged.append(&mut agent.timeline);
                    if merged.len() > 1_000 {
                        let overflow = merged.len() - 1_000;
                        merged = merged.split_off(overflow);
                    }
                    agent.timeline = merged;
                    found = true;
                    break 'workspaces;
                }
            }
        }
        found && self.selected_agent == agent_id
    }

    /// Appends or replaces one bridge-produced live timeline row. Returns true when it belongs to
    /// the selected agent and the timeline view should stick to the bottom.
    pub(crate) fn append_live_agent_entry(&mut self, agent_id: &str, entry: TimelineEntry) -> bool {
        let mut found = false;
        'workspaces: for workspace in &mut self.workspaces {
            for agent in &mut workspace.agents {
                if agent.id == agent_id {
                    if let Some(existing) = agent
                        .timeline
                        .iter_mut()
                        .find(|existing| existing.id == entry.id)
                    {
                        *existing = entry;
                    } else {
                        if agent.timeline.len() >= 1_000 {
                            agent.timeline.remove(0);
                        }
                        agent.timeline.push(entry);
                    }
                    found = true;
                    break 'workspaces;
                }
            }
        }
        found && self.selected_agent == agent_id
    }

    /// Adds or replaces one pending permission on the live projection. Returns true when the
    /// selected agent is affected.
    pub(crate) fn upsert_live_permission(
        &mut self,
        agent_id: &str,
        request: &PermissionRequest,
    ) -> bool {
        let Some(agent) = self.agent_mut(&request.workspace_id, agent_id) else {
            return false;
        };
        if let Some(existing) = agent
            .pending_permissions
            .iter_mut()
            .find(|existing| existing.id == request.id)
        {
            *existing = request.clone();
        } else {
            agent.pending_permissions.push(request.clone());
        }
        agent.status = AgentStatus::WaitingForPermission;
        self.selected_agent == agent_id
    }

    /// Removes a resolved permission from the live projection. Returns true when the selected
    /// agent is affected.
    pub(crate) fn resolve_live_permission(&mut self, agent_id: &str, permission_id: &str) -> bool {
        let mut affected = false;
        'workspaces: for workspace in &mut self.workspaces {
            for agent in &mut workspace.agents {
                if agent.id == agent_id {
                    let before = agent.pending_permissions.len();
                    agent
                        .pending_permissions
                        .retain(|request| request.id != permission_id);
                    affected = before != agent.pending_permissions.len();
                    break 'workspaces;
                }
            }
        }
        affected && self.selected_agent == agent_id
    }

    pub fn selected_workspace(&self) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == self.selected_workspace)
    }

    pub fn selected_agent(&self) -> Option<&AgentSession> {
        self.selected_workspace().and_then(|workspace| {
            workspace
                .agents
                .iter()
                .find(|agent| agent.id == self.selected_agent)
        })
    }

    fn selected_composer_key(&self) -> Option<ComposerDraftKey> {
        self.selected_agent()
            .map(|agent| ComposerDraftKey::new(&self.selected_workspace, &agent.id))
    }

    fn store_active_composer_draft(&mut self) {
        let Some(owner) = self.composer_owner.clone() else {
            return;
        };
        if self.composer.text.is_empty() {
            self.composer_drafts.remove(&owner);
        } else {
            self.composer_drafts
                .insert(owner, self.composer.text.clone());
        }
    }

    fn sync_composer_owner(&mut self) {
        let selected = self.selected_composer_key();
        if self.composer_owner.as_ref() == selected.as_ref() {
            return;
        }
        self.store_active_composer_draft();
        let restored = selected
            .as_ref()
            .and_then(|selected| self.composer_drafts.remove(selected))
            .unwrap_or_default();
        self.composer.replace_text(restored);
        self.composer_owner = selected;
    }

    pub(crate) fn selected_composer_mut(&mut self) -> &mut TextEdit {
        self.sync_composer_owner();
        &mut self.composer
    }

    pub(crate) fn selected_permission_request(&self) -> Option<&PermissionRequest> {
        let agent = self.selected_agent()?;
        if self.live_mode {
            return agent
                .pending_permissions
                .iter()
                .find(|request| request.belongs_to(&self.selected_workspace, &agent.id));
        }
        self.pending_permission
            .as_ref()
            .filter(|request| request.belongs_to(&self.selected_workspace, &agent.id))
    }

    fn agent_mut(&mut self, workspace_id: &str, agent_id: &str) -> Option<&mut AgentSession> {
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
            });
        }
    }

    fn append_selected_entry(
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
        }
    }

    fn stop_streaming_entries(&mut self, workspace_id: &str, agent_id: &str) {
        if let Some(agent) = self.agent_mut(workspace_id, agent_id) {
            for entry in &mut agent.timeline {
                entry.streaming = false;
            }
        }
    }

    pub(crate) fn append_streaming_mock_reply(&mut self) {
        let provider = self
            .selected_agent()
            .map(|agent| agent.provider.clone())
            .unwrap_or_else(|| "Agent".to_owned());
        self.append_selected_entry(
            TimelineKind::Assistant,
            &provider,
            "The agent is composing a deterministic mock streaming response; no live token stream exists in this shell.".to_owned(),
            true,
        );
    }

    pub(crate) fn append_permission_tool_entry(&mut self, request: &PermissionRequest) {
        self.append_agent_entry(
            &request.workspace_id,
            &request.agent_id,
            TimelineKind::Tool,
            &request.tool_name,
            format!("Permission requested: {}", request.summary),
            false,
        );
    }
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
    }
}

/// Selects a workspace, choosing its first agent session when one exists and
/// clearing the agent selection when the workspace has no agents.
pub(crate) fn select_workspace(state: &mut State, workspace_id: &str) {
    let next = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .map(|workspace| {
            (
                workspace.id.clone(),
                workspace
                    .agents
                    .first()
                    .map(|agent| agent.id.clone())
                    .unwrap_or_default(),
            )
        });
    if let Some((workspace_id, agent_id)) = next {
        state.selected_workspace = workspace_id;
        state.selected_agent = agent_id;
        state.sync_composer_owner();
        state.retain_selected_workspace_plugin_panels();
        state.notify_selected_agent();
        state.notify_plugin_workspace();
    }
}

/// Selects an agent session after verifying that it belongs to its workspace.
pub(crate) fn select_agent(state: &mut State, workspace_id: &str, agent_id: &str) {
    let exists = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .is_some_and(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id));
    if exists {
        state.selected_workspace = workspace_id.to_owned();
        state.selected_agent = agent_id.to_owned();
        state.sync_composer_owner();
        state.retain_selected_workspace_plugin_panels();
        state.notify_selected_agent();
        state.notify_plugin_workspace();
    }
}

/// Submits a prompt through the live bridge when connected, or records it in the mock
/// outgoing-action log and mirrors it in the selected timeline outside live mode.
pub(crate) fn submit_prompt(state: &mut State, tx: &mut Tx) {
    state.sync_composer_owner();
    let prompt = state.composer.text.trim().to_owned();
    if prompt.is_empty() || !state.is_connected() {
        return;
    }
    let selected = state
        .selected_agent()
        .map(|agent| (state.selected_workspace.clone(), agent.id.clone()));
    let Some((workspace_id, agent_id)) = selected else {
        return;
    };
    let draft_key = ComposerDraftKey::new(&workspace_id, &agent_id);

    if state.live_mode {
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::SendPrompt {
                    agent_id: agent_id.clone(),
                    text: prompt.clone(),
                })
                .is_ok()
        });
        if sent {
            state.composer.clear();
            state.composer_drafts.remove(&draft_key);
            tx.scroll_to_bottom("timeline-scroll");
        } else {
            state.visible_error = Some(VisibleError {
                title: "Prompt not sent".to_owned(),
                message: "The daemon bridge is not available".to_owned(),
            });
        }
        return;
    }

    state
        .outgoing_actions
        .push(MockOutgoingAction::PromptSubmitted {
            workspace_id: workspace_id.clone(),
            agent_id: agent_id.clone(),
            prompt: prompt.clone(),
        });
    state.append_selected_entry(TimelineKind::User, "You", prompt, false);
    state.append_selected_entry(
        TimelineKind::System,
        "System",
        "Prompt recorded in deterministic mock state; it was not sent to a daemon.".to_owned(),
        false,
    );
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Streaming);
    state.append_streaming_mock_reply();
    state.composer.clear();
    state.composer_drafts.remove(&draft_key);
    tx.scroll_to_bottom("timeline-scroll");
}

/// Sends a user interrupt through the live bridge, or records one for an active mock session.
pub(crate) fn interrupt_selected_agent(state: &mut State) {
    let selected = state.selected_agent().map(|agent| {
        (
            state.selected_workspace.clone(),
            agent.id.clone(),
            agent.status,
        )
    });
    let Some((workspace_id, agent_id, status)) = selected else {
        return;
    };
    if !matches!(
        status,
        AgentStatus::Streaming | AgentStatus::WaitingForPermission
    ) {
        return;
    }
    if state.live_mode {
        if !state.is_connected() {
            state.visible_error = Some(VisibleError {
                title: "Interrupt not sent".to_owned(),
                message: "The desktop is not connected to the daemon".to_owned(),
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
        if !sent {
            state.visible_error = Some(VisibleError {
                title: "Interrupt not sent".to_owned(),
                message: "The daemon bridge is not available".to_owned(),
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
    state.set_agent_status(&workspace_id, &agent_id, AgentStatus::Idle);
    if state
        .pending_permission
        .as_ref()
        .is_some_and(|request| request.belongs_to(&workspace_id, &agent_id))
    {
        state.pending_permission = None;
    }
}

/// Answers the visible permission request through the live bridge, or appends the answer to
/// the mock outgoing-action log and deterministic timeline outside live mode.
pub(crate) fn respond_to_permission(state: &mut State, approved: bool) {
    let Some(request) = state.selected_permission_request().cloned() else {
        return;
    };
    let Some(selected_agent_id) = state.selected_agent().map(|agent| agent.id.clone()) else {
        return;
    };
    if !request.belongs_to(&state.selected_workspace, &selected_agent_id) {
        return;
    }
    if state.live_mode {
        if !state.is_connected() {
            state.visible_error = Some(VisibleError {
                title: "Permission response not sent".to_owned(),
                message: "The desktop is not connected to the daemon".to_owned(),
            });
            return;
        }
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::RespondPermission {
                    agent_id: request.agent_id.clone(),
                    permission_id: request.id.clone(),
                    approved,
                })
                .is_ok()
        });
        if !sent {
            state.visible_error = Some(VisibleError {
                title: "Permission response not sent".to_owned(),
                message: "The daemon bridge is not available".to_owned(),
            });
        }
        return;
    }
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
    if was_waiting_for_permission {
        state.set_agent_status(&request.workspace_id, &request.agent_id, AgentStatus::Idle);
    }
}

/// Selects a plugin in the settings catalog. In live mode the explicit selection also asks the
/// bridge for that plugin's bounded log tail.
pub(crate) fn select_plugin(state: &mut State, plugin_id: &str) {
    if state.plugins.iter().any(|plugin| plugin.id == plugin_id) {
        state.selected_plugin = plugin_id.to_owned();
        if state.live_mode {
            state.request_plugin_logs(plugin_id);
        }
    }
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
            title: format!("Plugin {} not sent", action.label().to_lowercase()),
            message: "The desktop is not connected to the daemon".to_owned(),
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
            title: format!("Plugin {} not sent", action.label().to_lowercase()),
            message: "The daemon bridge is not available".to_owned(),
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
    if !state.live_mode {
        return;
    }
    if !state.is_connected() {
        state.visible_error = Some(VisibleError {
            title: "Plugin action not sent".to_owned(),
            message: "The desktop is not connected to the daemon".to_owned(),
        });
        return;
    }
    let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
        commands
            .send(BridgeCommand::DispatchPluginUiEvent {
                plugin_id: plugin_id.to_owned(),
                panel_id: panel_id.to_owned(),
                revision,
                handler_id,
            })
            .is_ok()
    });
    if !sent {
        state.visible_error = Some(VisibleError {
            title: "Plugin action not sent".to_owned(),
            message: "The daemon bridge is not available".to_owned(),
        });
    }
}

/// Applies the local-plugin counter transition entirely inside mock UI state.
pub(crate) fn increment_plugin_counter(state: &mut State) {
    if state.live_mode {
        return;
    }
    let plugin_enabled = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == state.selected_plugin)
        .is_some_and(|plugin| plugin.enabled);
    if !plugin_enabled {
        return;
    }
    let input_value = state.counter.value;
    let value = input_value + 1;
    let plugin_id = state.selected_plugin.clone();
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

/// Dismisses the visible recoverable error banner.
pub(crate) fn dismiss_error(state: &mut State) {
    state.visible_error = None;
}

/// The deterministic permission request used by the pending-permission scene and tests.
pub(crate) fn sample_permission(state: &State) -> PermissionRequest {
    PermissionRequest {
        id: "perm-001".to_owned(),
        workspace_id: state.selected_workspace.clone(),
        agent_id: state.selected_agent.clone(),
        tool_name: "Bash".to_owned(),
        summary: "Run cargo test -p paseo-desktop".to_owned(),
        detail: "The mock agent requests permission to run the desktop crate's test suite. Approving or denying only records UI intent.".to_owned(),
    }
}
