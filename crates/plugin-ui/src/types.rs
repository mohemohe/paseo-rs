use paseo_plugin_runtime::PluginError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc::Sender};

use crate::runtime::WorkerCommand;

/// Serializable icon description accepted by the local-plugin client subset.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum PluginIcon {
    Named(String),
    InlineSvg(String),
}

/// Owned workspace panel metadata. The component function itself remains
/// thread-confined inside the Boa worker and is deliberately absent here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspacePanelContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub context: String,
    pub locations: Vec<String>,
}

/// Owned command-center item metadata.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandCenterItemContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub context: String,
}

/// Owned composer pill metadata. `key` is runtime-unique because the same
/// contribution id may legitimately be registered once per agent/workspace.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComposerPillContribution {
    pub key: String,
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub label: Option<String>,
}

/// Owned picker metadata and the serializable shape used by the search RPC.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachmentSourceContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub picker_title: String,
    pub search_placeholder: String,
    pub method: String,
    pub output: Option<crate::PluginSchemaShape>,
}

/// Current active contribution snapshot maintained by the worker.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginContributions {
    pub workspace_panels: Vec<WorkspacePanelContribution>,
    pub command_center_items: Vec<CommandCenterItemContribution>,
    #[serde(default)]
    pub attachment_sources: Vec<AttachmentSourceContribution>,
    pub composer_pills: Vec<ComposerPillContribution>,
}

/// Structured non-fatal or fatal diagnostic emitted by the compatibility runtime.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUiDiagnostic {
    pub kind: PluginUiDiagnosticKind,
    pub phase: String,
    pub message: String,
    pub module: Option<String>,
    pub api: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PluginUiDiagnosticKind {
    Module,
    UnsupportedModule,
    ContributionValidation,
    MissingDefaultExport,
    MissingCleanup,
    Evaluation,
    Cleanup,
    Render,
    RpcSchema,
    Transport,
    Job,
    UnsupportedApi,
    Console,
}

impl PluginUiDiagnostic {
    pub fn new(
        kind: PluginUiDiagnosticKind,
        phase: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            phase: phase.into(),
            message: message.into(),
            module: None,
            api: None,
        }
    }

    pub fn from_error(kind: PluginUiDiagnosticKind, phase: &str, error: &PluginError) -> Self {
        Self::new(kind, phase, error.to_string())
    }
}

/// Neutral host component kinds supported by this compatibility layer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum HostComponentKind {
    View,
    Text,
    Pressable,
    Markdown,
    ExternalLink,
}

/// One owned UI tree node. Event callbacks are represented only by opaque IDs;
/// no Boa object or function ever leaves the runtime worker.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NeutralNode {
    Element {
        component: HostComponentKind,
        key: Option<String>,
        props: BTreeMap<String, Value>,
        style: BTreeMap<String, Value>,
        accessibility_role: Option<String>,
        accessibility_label: Option<String>,
        events: BTreeMap<String, u64>,
        children: Vec<NeutralNode>,
    },
    Text {
        text: String,
    },
    Empty,
}

/// A rendered panel tree plus the revision required when dispatching events.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct NeutralUiTree {
    pub panel_id: String,
    pub instance_id: u64,
    pub revision: u64,
    pub root: NeutralNode,
}

/// Serializable render input supplied by the host adapter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PanelRenderInput {
    pub workspace_id: String,
    pub workspace_name: String,
    pub theme: PanelTheme,
    pub layout: PanelLayout,
    pub browser_available: bool,
}

impl PanelRenderInput {
    pub fn new(workspace_id: impl Into<String>, workspace_name: impl Into<String>) -> Self {
        let workspace_id = workspace_id.into();
        Self {
            workspace_id,
            workspace_name: workspace_name.into(),
            theme: PanelTheme::default(),
            layout: PanelLayout::default(),
            browser_available: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PanelTheme {
    pub colors: BTreeMap<String, String>,
}

impl Default for PanelTheme {
    fn default() -> Self {
        Self {
            colors: BTreeMap::from([
                ("surface0".to_owned(), "#101418".to_owned()),
                ("foreground".to_owned(), "#f3f6f8".to_owned()),
                ("foregroundMuted".to_owned(), "#9aa7b2".to_owned()),
                ("accent".to_owned(), "#4f8cff".to_owned()),
                ("accentForeground".to_owned(), "#ffffff".to_owned()),
                ("statusDanger".to_owned(), "#ff657a".to_owned()),
            ]),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PanelLayout {
    pub compact: bool,
}

/// Owned events produced by the worker for a later Rune or desktop adapter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PluginUiEvent {
    ContributionsChanged {
        contributions: PluginContributions,
    },
    PanelRendered {
        tree: NeutralUiTree,
    },
    OpenPanelRequested {
        panel_id: String,
        workspace_id: Option<String>,
    },
    OpenBrowserRequested {
        url: String,
        workspace_id: Option<String>,
    },
    Diagnostic {
        diagnostic: PluginUiDiagnostic,
    },
    Console {
        stream: ConsoleStream,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ConsoleStream {
    Stdout,
    Stderr,
}

/// Snapshot agent shape used by the fixture subscription subset.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginAgent {
    pub id: String,
    pub workspace_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PluginAgentUpdate {
    Remove { agent_id: String },
    Upsert { agent: PluginAgent },
}

/// Events a host may send for one active `agents.list` subscription.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PluginAgentSubscriptionEvent {
    Snapshot { agents: Vec<PluginAgent> },
    Update { update: PluginAgentUpdate },
    Closed { reason: Option<String> },
}

/// Owned host-side error for asynchronous client services.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostCallError {
    pub message: String,
}

impl HostCallError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for HostCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HostCallError {}

/// Exactly-once completion handle passed to an asynchronous host service.
pub struct HostCompletion<T> {
    callback: Arc<dyn Fn(T) + Send + Sync>,
    sent: Arc<AtomicBool>,
}

impl<T> Clone for HostCompletion<T> {
    fn clone(&self) -> Self {
        Self {
            callback: self.callback.clone(),
            sent: self.sent.clone(),
        }
    }
}

impl<T> HostCompletion<T> {
    pub fn new(callback: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self {
            callback: Arc::new(callback),
            sent: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn complete(self, value: T) {
        if !self.sent.swap(true, Ordering::SeqCst) {
            (self.callback)(value);
        }
    }
}

/// Sink passed to the host for subscription events. Events are owned and are
/// discarded by the worker after abort or plugin cleanup.
#[derive(Clone)]
pub struct AgentEventSink {
    pub(crate) commands: Sender<WorkerCommand>,
    pub(crate) operation_id: u64,
}

impl AgentEventSink {
    pub fn snapshot(&self, agents: Vec<PluginAgent>) {
        let _ = self.commands.send(WorkerCommand::AgentSubscriptionEvent {
            operation_id: self.operation_id,
            event: PluginAgentSubscriptionEvent::Snapshot { agents },
        });
    }

    pub fn update(&self, update: PluginAgentUpdate) {
        let _ = self.commands.send(WorkerCommand::AgentSubscriptionEvent {
            operation_id: self.operation_id,
            event: PluginAgentSubscriptionEvent::Update { update },
        });
    }

    pub fn closed(&self, reason: Option<String>) {
        let _ = self.commands.send(WorkerCommand::AgentSubscriptionEvent {
            operation_id: self.operation_id,
            event: PluginAgentSubscriptionEvent::Closed { reason },
        });
    }
}

/// RPC invocation requested by plugin JavaScript.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RpcInvocation {
    pub operation_id: u64,
    pub method: String,
    pub input: Value,
}

/// Agent-list invocation requested by plugin JavaScript.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentListInvocation {
    pub operation_id: u64,
    pub subscribe: bool,
}

/// Host services needed by the local-plugin compatibility subset. Methods are
/// called on the Boa worker thread, but implementations must complete through
/// the supplied owned handles and may use their own threads.
pub trait PluginClientHost: Send + Sync + 'static {
    fn invoke_rpc(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<Value, HostCallError>>,
    );

    fn cancel_rpc(&self, _operation_id: u64) {}

    fn list_agents(
        &self,
        invocation: AgentListInvocation,
        events: AgentEventSink,
        completion: HostCompletion<Result<(), HostCallError>>,
    );

    fn cancel_agents_list(&self, _operation_id: u64) {}
}

/// Shared owner-visible state updated only with owned values.
#[derive(Default)]
pub(crate) struct SharedPluginState {
    pub contributions: PluginContributions,
    pub diagnostics: Vec<PluginUiDiagnostic>,
    pub events: VecDeque<PluginUiEvent>,
}

pub(crate) type SharedStateHandle = Arc<Mutex<SharedPluginState>>;

pub(crate) fn lock_shared(
    shared: &SharedStateHandle,
) -> std::sync::MutexGuard<'_, SharedPluginState> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn emit_event(shared: &SharedStateHandle, event: PluginUiEvent) {
    lock_shared(shared).events.push_back(event);
}

pub(crate) fn emit_diagnostic(shared: &SharedStateHandle, diagnostic: PluginUiDiagnostic) {
    let mut shared = lock_shared(shared);
    shared.diagnostics.push(diagnostic.clone());
    shared
        .events
        .push_back(PluginUiEvent::Diagnostic { diagnostic });
}

pub(crate) fn replace_contributions(
    shared: &SharedStateHandle,
    contributions: PluginContributions,
) {
    let mut shared = lock_shared(shared);
    shared.contributions = contributions.clone();
    shared
        .events
        .push_back(PluginUiEvent::ContributionsChanged { contributions });
}
