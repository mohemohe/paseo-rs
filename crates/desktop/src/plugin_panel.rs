//! Live plugin workspace-panel runtime supervision.
//!
//! This module runs catalog decoding, Boa owner-handle calls, and plugin host callbacks away
//! from the Rune UI thread. It publishes only owned UI-ready snapshots to the desktop bridge.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use paseo_plugin_compiler::SemverRequirement;
use paseo_plugin_ui::{
    ClientPluginBundle, ComposerPillContribution, ComposerSurface, HostCallError, HostCompletion,
    NeutralNode, NeutralUiTree, PanelRenderInput, PluginClientHost, PluginComposerRequest,
    PluginEntities, PluginFileRequest, PluginFileTarget, PluginHostSummary, PluginPanelTab,
    PluginSessionRequest, PluginTabChange, PluginUiEvent, PluginUiRuntime, RpcEventSink,
    RpcInvocation, RpcOutput, RpcSubscriptionEvent,
};
use paseo_protocol::{PluginCatalogEntry, PluginRequirements};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;

use crate::file_panels::{FilePanelMount, FilePanelMounts, FilePanelsSnapshot, FileTabUpdate};
use crate::i18n::{Lang, LangHandle, tr, trf};
use crate::plugin_bundle_cache::BundleCache;
use crate::plugin_composer::{self, ComposerMount, ComposerSnapshot, PluginComposerEvent};
use crate::plugin_composers::PluginComposerCall;
use crate::plugin_shortcuts::PluginShortcuts;
use crate::plugin_sidebar_view::{self, SidebarViewEvent, SidebarViewMount};
use crate::preferences::PreferenceStore;
use crate::state::{
    OpenPluginPanels, PluginActionKind, PluginActionOutcome, PluginConsoleEntry,
    PluginInstallation, PluginPanelTarget, PluginRowInput, PluginRowKey, PluginRowSnapshot,
    PluginRows, PluginRuntimeDetails, PluginRuntimeSnapshot, PluginScreenRoute, PluginStatus,
    PluginWorkspacePanelSnapshot,
};

use crate::bridge::{
    BridgeEvent, BridgeWaker, ControlCommand, PluginFileCommand, PluginGalleryUpdate,
    PluginRpcControlRequest, PluginSessionCommand, PluginTimelineCommand, emit,
};

/// Upstream app version implemented by the desktop plugin host.
pub const PLUGIN_APP_COMPATIBILITY_VERSION: &str = "0.22.0";

fn plugin_app_compatibility_version() -> String {
    std::env::var("PASEO_PLUGIN_COMPATIBILITY_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| PLUGIN_APP_COMPATIBILITY_VERSION.to_owned())
}

// Runtime snapshots carry only text. Keep other errors (e.g. pill actions) in the runtime section.
pub(crate) fn is_app_requirement_error(message: &str) -> bool {
    message.starts_with("Invalid requirements.")
        || message.starts_with("Cannot check plugin \"")
        || (message.starts_with("Plugin \"") && message.contains("\" requires Paseo "))
        || (message.starts_with("requirements.") && message.contains(" が無効です: "))
        || (message.starts_with("プラグイン「")
            && (message.contains("」の要件を確認できません。")
                || message.contains("」には Paseo ")))
}

fn check_app_requirements(
    lang: Lang,
    plugin_id: &str,
    requirements: Option<&PluginRequirements>,
) -> Result<(), String> {
    let parse = |key: &str, range: &str| {
        SemverRequirement::parse_npm(range).map_err(|_| {
            trf(
                lang,
                "requirements.{0} が無効です: {1}。\">=0.8.0\" などの npm semver の範囲を指定してください。",
                &[key, &Value::from(range).to_string()],
            )
        })
    };
    let paseo = requirements.and_then(|r| r.paseo.as_deref());
    let app = requirements.and_then(|r| r.app.as_deref());
    let paseo_req = paseo.map(|range| parse("paseo", range)).transpose()?;
    let app_req = app.map(|range| parse("app", range)).transpose()?;
    // Legacy plugins without requirements.paseo (or requirements.app) are
    // allowed to load instead of being rejected for targeting pre-0.8 Paseo.
    let range = app.or(paseo).unwrap_or("*");
    let requirement = match app_req.or(paseo_req) {
        Some(req) => req,
        None => SemverRequirement::parse_npm(range)?,
    };
    let version = semver::Version::parse(&plugin_app_compatibility_version()).map_err(|_| {
        trf(
            lang,
            "プラグイン「{0}」の要件を確認できません。Paseo アプリのバージョンが不明です。アプリを更新してください。",
            &[plugin_id],
        )
    })?;
    if requirement.matches_app_version(&version) {
        return Ok(());
    }
    let subject = if app.is_some() {
        tr(lang, "Paseo アプリ")
    } else {
        "Paseo"
    };
    let action = if app.is_none() && paseo.is_none() {
        "このプラグインには requirements.paseo がなく、0.8 より前の Paseo が対象です。作者に移行を依頼してください: https://paseo.sh/docs/plugins/migration"
    } else {
        "互換性のあるバージョンのプラグインを使うか、アプリを更新してください。"
    };
    Err(trf(
        lang,
        "プラグイン「{0}」には {1} {2} が必要です。現在のアプリのバージョンは {3} です。{4}",
        &[
            plugin_id,
            subject,
            range,
            &version.to_string(),
            tr(lang, action),
        ],
    ))
}

pub(crate) fn resolve_panel_location<'a>(
    locations: &'a [String],
    requested: Option<&str>,
) -> Option<&'a str> {
    if let Some(requested) = requested {
        return locations
            .iter()
            .map(String::as_str)
            .find(|&location| location == requested);
    }
    Some(
        locations
            .iter()
            .find(|location| location.as_str() == "workspace")
            .or_else(|| locations.first())
            .map(String::as_str)
            .unwrap_or("workspace"),
    )
}

const EVENT_POLL: Duration = Duration::from_millis(20);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(650);
const SUPERVISOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(900);

#[derive(Clone)]
pub(crate) enum PluginPanelCommand {
    TimelineRows(PluginRows),
    TransformTimeline(Box<crate::timeline_transform::TransformRequest>),
    PluginsReplaced(Vec<PluginInstallation>),
    SetPluginApprovals {
        allowed: BTreeSet<String>,
        bypass: bool,
    },
    PluginActionFinished {
        plugin_id: String,
        action: PluginActionKind,
        outcome: PluginActionOutcome,
    },
    CatalogLoaded(Vec<PluginCatalogEntry>),
    CatalogFailed {
        code: Option<String>,
        message: String,
    },
    DirectoryChanged {
        panel_workspaces: BTreeMap<String, String>,
        workspace_ids: BTreeSet<String>,
        /// What the entity hooks read, unless this change cannot affect it.
        entities: Option<Arc<PluginEntities>>,
    },
    /// Every terminal of the host of this id as `PluginEntities` holds them, or why it cannot
    /// list them.
    TerminalsChanged(String, Result<Vec<String>, String>),
    CompactChanged(bool),
    NavigationChanged {
        current_screen: Option<PluginScreenRoute>,
        sidebar_visible: bool,
        /// `AppSettings::hidden_sidebar_items`.
        hidden_items: crate::preferences::HiddenSidebarItems,
        sidebar_view: SidebarViewMount,
    },
    WorkspaceChanged {
        theme: crate::theme::PluginTheme,
        host_label: String,
        workspace_id: String,
        workspace_name: String,
        open_panels: OpenPluginPanels,
    },
    DispatchUiEvent {
        plugin_id: String,
        panel_id: String,
        revision: u64,
        handler_id: u64,
        payload: Option<Value>,
    },
    RunCommand {
        plugin_id: String,
        command: PluginCommandRef,
        target: paseo_plugin_ui::CommandTarget,
    },
    OpenNotification {
        plugin_id: String,
        opened: paseo_plugin_ui::PluginNotificationOpened,
    },
    /// Runs the action of a plugin composer pill, or of the menu item at `path`.
    PressComposerPill {
        plugin_id: String,
        pill_key: String,
        path: Vec<String>,
    },
    /// What became of the page of an `HtmlFrame`.
    HtmlFrame {
        plugin_id: String,
        frame: String,
        event: paseo_plugin_ui::HtmlFrameEvent,
    },
    /// The visible composer, or the popover open over it, changed.
    ComposerChanged(ComposerMount),
    /// A panel's tab was closed in the Explorer, which hides the others without closing them.
    PanelTabClosed {
        plugin_id: String,
        tab: PluginPanelTab,
    },
    /// The user dismissed the popover of a plugin's sidebar item.
    CloseSidebarPopover {
        plugin_id: String,
    },
    /// The files plugins' file panels show, in every tab that was opened once.
    FilePanelsChanged(FilePanelMounts),
    /// The daemon reported `plugin_settings_changed`: mounted `useSettings` hooks for
    /// that settings definition read it again (upstream invalidates `pluginSettingsKey`).
    SettingsChanged {
        plugin_id: String,
        settings_id: String,
    },
    Shutdown,
}

/// A command center item with an `onSelect`, a slash command, or an action.
#[derive(Clone)]
pub(crate) enum PluginCommandRef {
    Item(String),
    Slash {
        name: String,
        args: String,
    },
    Action {
        run_id: u64,
        id: String,
        /// The mounted components to ask first, innermost first.
        surfaces: Vec<u64>,
    },
}

/// Owner of the dedicated plugin panel supervisor thread. Dropping it requests bounded
/// cleanup; if a plugin runtime wedges, the supervisor is detached rather than blocking callers.
pub(crate) struct PluginPanelSupervisor {
    commands: Sender<PluginPanelCommand>,
    done: Option<Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PluginPanelSupervisor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        control_commands: tokio_mpsc::Sender<ControlCommand>,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
        home: &std::path::Path,
        server_id: &str,
        role: crate::live::WindowRole,
        lang: LangHandle,
        timelines: tokio_mpsc::UnboundedSender<PluginTimelineCommand>,
    ) -> io::Result<Self> {
        let home = home.to_owned();
        let server_id = server_id.to_owned();
        let (commands, command_receiver) = channel();
        let own_commands = commands.clone();
        let (done, done_receiver) = channel();
        let thread = thread::Builder::new()
            .name("paseo-desktop-plugin-panels".to_owned())
            .spawn(move || {
                let mut supervisor = SupervisorState::new(control_commands, events, waker);
                if role == crate::live::WindowRole::Primary {
                    supervisor.catalog_cache = BundleCache::load(&home, &server_id);
                }
                supervisor.lang = lang;
                supervisor.timelines = timelines;
                supervisor.own_commands = Some(own_commands);
                supervisor.server_id = server_id;
                supervisor.settings = Arc::new(Mutex::new(PreferenceStore::load_for_window(
                    home.join("desktop/plugin-settings.json"),
                )));
                supervisor.run(command_receiver);
                let _ = done.send(());
            })?;
        Ok(Self {
            commands,
            done: Some(done_receiver),
            thread: Some(thread),
        })
    }

    pub(crate) fn send(&self, command: PluginPanelCommand) {
        let _ = self.commands.send(command);
    }

    pub(crate) fn shutdown(&mut self, timeout: Duration) {
        let _ = self.commands.send(PluginPanelCommand::Shutdown);
        let finished = self
            .done
            .take()
            .is_some_and(|done| done.recv_timeout(timeout).is_ok());
        if finished && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for PluginPanelSupervisor {
    fn drop(&mut self) {
        self.shutdown(SUPERVISOR_SHUTDOWN_TIMEOUT);
    }
}

impl PluginRowInput {
    pub(crate) fn version(&self) -> Option<u64> {
        let n = &self.item.version;
        n.as_u64().filter(|v| *v > 0).or_else(|| {
            let v = n.as_f64()?;
            (v >= 1.0 && v.fract() == 0.0 && v < u64::MAX as f64).then_some(v as u64)
        })
    }

    fn render_input(
        &self,
        key: &PluginRowKey,
        version: u64,
    ) -> paseo_plugin_ui::TimelineRenderInput {
        paseo_plugin_ui::TimelineRenderInput {
            agent_id: key.agent.clone(),
            item_id: key.item.clone(),
            kind: self.item.kind.clone(),
            version,
            data: self.item.data.clone(),
            timestamp_ms: self.timestamp_ms,
            host_id: key.server.clone(),
            host_label: self.host_label.clone(),
            theme: self.theme.panel_theme(),
            layout: paseo_plugin_ui::PanelLayout {
                compact: self.compact,
            },
            platform: "web".into(),
        }
    }
}

#[derive(Default)]
struct ActivePanelInstance {
    instance_id: u64,
    workspace_id: String,
    /// What the instance calls its tab, and whether it has unsaved changes.
    title: Option<String>,
    modified: bool,
}

/// Where the plugin settings file keeps the `tab.state` of a plugin's panel.
fn tab_state_key(server: &str, plugin: &str, tab: &PluginPanelTab) -> String {
    let file = tab.file.as_ref().map(|(_, path)| path);
    serde_json::json!([
        "tab",
        server,
        plugin,
        tab.panel_id,
        tab.location,
        tab.workspace_id,
        tab.agent_id,
        file
    ])
    .to_string()
}

/// The [`tab_state_key`]s of every panel that kept a state for one file's tab.
fn file_state_keys(
    settings: &PreferenceStore,
    server: &str,
    (workspace, path): &(String, String),
) -> Vec<(String, Vec<Value>)> {
    let keys = settings.keys().filter(|key| key.starts_with("[\"tab\","));
    keys.filter_map(|key| {
        let parts: Vec<Value> = serde_json::from_str(key).ok()?;
        let is = |index: usize, name: &str| parts.get(index).is_some_and(|part| part == name);
        (is(1, server) && is(4, "file") && is(5, workspace) && is(7, path))
            .then(|| (key.clone(), parts))
    })
    .collect()
}

fn moved_file_state(mut parts: Vec<Value>, path: &str) -> String {
    parts[7] = path.into();
    Value::from(parts).to_string()
}

impl PluginRuntimeDetails {
    pub(crate) fn append_console(
        &mut self,
        stream: paseo_plugin_ui::ConsoleStream,
        message: String,
    ) {
        const BYTES: usize = 16 * 1024;
        let message = if message.len() > BYTES {
            message[message.ceil_char_boundary(message.len() - BYTES)..].to_owned()
        } else {
            message
        };
        self.console
            .push_back(PluginConsoleEntry { stream, message });
        let mut bytes: usize = self.console.iter().map(|line| line.message.len()).sum();
        while self.console.len() > 200 || bytes > BYTES {
            bytes -= self.console.pop_front().unwrap().message.len();
        }
    }
}

// Map membership doubles as the pending flag. Cleanup and console changes
// share a snapshot so neither can overwrite a newer field at UI drain time.
#[derive(Clone, Debug, Default)]
pub struct PendingRuntimeDetails(Arc<Mutex<BTreeMap<String, PluginRuntimeDetails>>>);

impl PartialEq for PendingRuntimeDetails {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl PendingRuntimeDetails {
    fn publish(
        &self,
        id: &str,
        details: &PluginRuntimeDetails,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) {
        let first = lock(&self.0)
            .insert(id.to_owned(), details.clone())
            .is_none();
        if first {
            let _ = emit(
                events,
                waker,
                BridgeEvent::PluginGallery(PluginGalleryUpdate::RuntimeDetails(
                    id.to_owned(),
                    self.clone(),
                )),
            );
        }
    }

    pub(crate) fn take(&self, id: &str) -> Option<PluginRuntimeDetails> {
        lock(&self.0).remove(id)
    }
}

struct RuntimeEntry {
    details: PluginRuntimeDetails,
    bundle_hash: Option<String>,
    error: Option<String>,
    last_shutdown_cleanup_invoked: bool,
    host: Option<Arc<DesktopPluginHost>>,
    runtime: Option<PluginUiRuntime>,
    pending_start: Option<ClientPluginBundle>,
    /// The host's catalog told what its client is.
    known: bool,
    timeline: BTreeMap<PluginRowKey, PluginRowSnapshot>,
    panels: BTreeMap<(PluginPanelTarget, String), PluginWorkspacePanelSnapshot>,
    active_panel_instances: BTreeMap<(PluginPanelTarget, String), ActivePanelInstance>,
    /// The instance of the sidebar item whose popover is open.
    sidebar_popover: Option<u64>,
    /// By item and workspace; `None` when the item failed to draw there.
    row_badges: BTreeMap<(String, String), Option<Arc<paseo_plugin_ui::NeutralUiTree>>>,
    /// What this plugin draws above the visible composer.
    composer: BTreeMap<ComposerSurface, Result<Arc<NeutralUiTree>, String>>,
    /// By panel and tab.
    file_panels: BTreeMap<(String, String), DrawnFilePanel>,
    /// The visible agent's pills in the last snapshot.
    composer_pills: Vec<ComposerPillContribution>,
    /// Whether the last snapshot had any pill. The UI names the visible composer only then.
    has_pills: bool,
}

struct DrawnFilePanel {
    mount: FilePanelMount,
    tree: Result<Arc<NeutralUiTree>, String>,
}

impl RuntimeEntry {
    fn apply_rendered_tree(&mut self, tree: paseo_plugin_ui::NeutralUiTree) -> bool {
        if let Some(current) = self
            .timeline
            .values_mut()
            .filter_map(|row| row.tree.as_mut())
            .find(|old| old.instance_id == tree.instance_id && old.panel_id == tree.panel_id)
        {
            // Revisions identify handlers. Text-only renders can reuse them.
            *current = Arc::new(tree);
            return true;
        }
        if let Some(current) = self
            .row_badges
            .values_mut()
            .flatten()
            .find(|old| old.instance_id == tree.instance_id)
        {
            *current = Arc::new(tree);
            return true;
        }
        if let Some(current) = self
            .composer
            .values_mut()
            .flatten()
            .find(|old| old.instance_id == tree.instance_id)
        {
            *current = Arc::new(tree);
            return true;
        }
        if let Some(current) = self
            .file_panels
            .values_mut()
            .filter_map(|panel| panel.tree.as_mut().ok())
            .find(|old| old.instance_id == tree.instance_id)
        {
            *current = Arc::new(tree);
            return true;
        }
        if let Some((key, _)) = self
            .active_panel_instances
            .iter()
            .find(|(_, active)| active.instance_id == tree.instance_id)
            && let Some(panel) = self.panels.get_mut(key)
        {
            panel.tree = Some(tree);
            panel.error = None;
            return true;
        }
        false
    }

    /// Unmounts the composer surfaces `keep` rejects; returns whether there were any.
    /// Tells the runtime of the composers the plugin reads.
    fn publish_composers(&self, plugin_id: &str, mount: &ComposerMount) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let used = runtime.contributions();
        let all = used.reads_composers;
        if all || !used.composer_items.is_empty() || !used.new_workspace_items.is_empty() {
            let toolbar = mount.toolbar.as_deref();
            let composers = mount.states.for_plugin(plugin_id, toolbar, all);
            let _ = runtime.set_composers(Arc::new(composers));
        }
    }

    fn unmount_composer(&mut self, keep: impl Fn(&ComposerSurface) -> bool) -> bool {
        let mut changed = false;
        self.composer.retain(|surface, tree| {
            let kept = keep(surface);
            if !kept {
                changed = true;
                if let (Ok(tree), Some(runtime)) = (tree, &self.runtime) {
                    let _ = runtime.unmount_workspace_panel(tree.instance_id);
                }
            }
            kept
        });
        changed
    }

    fn empty() -> Self {
        Self {
            bundle_hash: None,
            error: None,
            details: PluginRuntimeDetails::default(),
            last_shutdown_cleanup_invoked: false,
            host: None,
            runtime: None,
            pending_start: None,
            known: false,
            timeline: BTreeMap::new(),
            panels: BTreeMap::new(),
            active_panel_instances: BTreeMap::new(),
            sidebar_popover: None,
            row_badges: BTreeMap::new(),
            composer: BTreeMap::new(),
            file_panels: BTreeMap::new(),
            composer_pills: Vec::new(),
            has_pills: false,
        }
    }
}

#[derive(Clone, Copy)]
enum RenderScope {
    All,
    Navigation,
}

struct SupervisorState {
    lang: LangHandle,
    workspace_ids: Arc<Mutex<BTreeSet<String>>>,
    server_id: String,
    settings: Arc<Mutex<PreferenceStore>>,
    control_commands: tokio_mpsc::Sender<ControlCommand>,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    plugins: BTreeMap<String, PluginInstallation>,
    approved_plugins: BTreeSet<String>,
    bypass_approvals: bool,
    // Reported even before approval, but never started.
    incompatible_plugins: BTreeSet<String>,
    entries: BTreeMap<String, RuntimeEntry>,
    pending_details: PendingRuntimeDetails,
    // A removed plugin can be reinstalled before its previous worker exits.
    pending_shutdowns: BTreeMap<String, PendingShutdown>,
    catalog_cache: BundleCache,
    catalog_retry: bool,
    restart_pending: BTreeSet<String>,
    /// The language the runtimes started in.
    presented_in: Option<Lang>,
    catalog_in_flight: bool,
    catalog_stale: bool,
    panel_workspaces: BTreeMap<String, String>,
    entities: Arc<PluginEntities>,
    requested_rows: PluginRows,
    current_screen: Option<PluginScreenRoute>,
    compact: bool,
    sidebar_visible: bool,
    hidden_items: crate::preferences::HiddenSidebarItems,
    sidebar_view: SidebarViewMount,
    workspace_input: Option<PanelRenderInput>,
    open_panels: OpenPluginPanels,
    composer: ComposerMount,
    file_panels: FilePanelMounts,
    timelines: tokio_mpsc::UnboundedSender<PluginTimelineCommand>,
    /// Where the terminals are reported while a plugin shows them.
    own_commands: Option<Sender<PluginPanelCommand>>,
    /// The plugins that show terminals.
    terminal_readers: BTreeSet<String>,
    /// The other hosts whose terminals were asked for.
    terminal_hosts: BTreeSet<String>,
    /// The terminals of each host, or why it cannot list them.
    terminals: BTreeMap<String, Result<Vec<String>, String>>,
}

impl SupervisorState {
    fn new(
        control_commands: tokio_mpsc::Sender<ControlCommand>,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        Self {
            lang: LangHandle::default(),
            control_commands,
            events,
            waker,
            workspace_ids: Arc::default(),
            server_id: String::new(),
            settings: Arc::default(),
            plugins: BTreeMap::new(),
            approved_plugins: BTreeSet::new(),
            bypass_approvals: false,
            incompatible_plugins: BTreeSet::new(),
            entries: BTreeMap::new(),
            pending_details: PendingRuntimeDetails::default(),
            pending_shutdowns: BTreeMap::new(),
            catalog_cache: BundleCache::default(),
            catalog_retry: false,
            restart_pending: BTreeSet::new(),
            presented_in: None,
            catalog_in_flight: false,
            catalog_stale: false,
            panel_workspaces: BTreeMap::new(),
            entities: Arc::default(),
            requested_rows: PluginRows::new(),
            current_screen: None,
            compact: false,
            sidebar_visible: true,
            hidden_items: BTreeSet::new(),
            sidebar_view: SidebarViewMount::default(),
            workspace_input: None,
            open_panels: BTreeSet::new(),
            composer: ComposerMount::default(),
            file_panels: FilePanelMounts::default(),
            timelines: tokio_mpsc::unbounded_channel().0,
            own_commands: None,
            terminal_readers: BTreeSet::new(),
            terminal_hosts: BTreeSet::new(),
            terminals: BTreeMap::new(),
        }
    }

    fn run(mut self, commands: Receiver<PluginPanelCommand>) {
        let mut open = true;
        while open {
            match commands.recv_timeout(EVENT_POLL) {
                Ok(command) => {
                    open = !matches!(&command, PluginPanelCommand::Shutdown);
                    self.process_command(command);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if open {
                self.follow_language();
                self.poll_shutdowns();
                self.drain_runtime_events();
            }
        }
        self.shutdown_all_runtimes();
    }

    fn replace_entities(&mut self, mut entities: PluginEntities) {
        entities.host.clone_from(&self.server_id);
        if !self.terminal_readers.is_empty() {
            self.observe_terminals(&entities.hosts, false);
        }
        entities.terminals.clear();
        entities.terminal_errors.clear();
        for (host, terminals) in &self.terminals {
            match terminals {
                Ok(terminals) => entities.terminals.extend_from_slice(terminals),
                Err(error) => {
                    let errors = &mut entities.terminal_errors;
                    errors.insert(host.clone(), error.clone());
                }
            }
        }
        if *self.entities == entities {
            return;
        }
        self.entities = Arc::new(entities);
        // Trees of components that read them arrive through `drain_runtime_events`.
        for runtime in self.entries.values().filter_map(|e| e.runtime.as_ref()) {
            let _ = runtime.set_entities(self.entities.clone());
        }
    }

    /// Asks for the terminals of the hosts that are online, once they are others.
    fn observe_terminals(&mut self, hosts: &[PluginHostSummary], first: bool) {
        let online = hosts.iter().filter(|host| host.status == "online");
        let others = online.filter(|host| host.server_id != self.server_id);
        let others: BTreeSet<_> = others.map(|host| host.server_id.clone()).collect();
        if !first && self.terminal_hosts == others {
            return;
        }
        let own = &self.server_id;
        self.terminals
            .retain(|host, _| host == own || others.contains(host));
        self.terminal_hosts.clone_from(&others);
        if let Some(commands) = self.own_commands.clone() {
            let request = PluginTimelineCommand::ObserveTerminals { others, commands };
            let _ = self.timelines.send(request);
        }
    }

    /// Running plugins present their labels and components in the new language.
    fn follow_language(&mut self) {
        let lang = self.lang.get();
        if self.presented_in == Some(lang) {
            return;
        }
        if self.presented_in.replace(lang).is_none() {
            return;
        }
        let runtimes = self.entries.values().filter_map(|e| e.runtime.as_ref());
        for runtime in runtimes {
            let _ = runtime.set_locale(crate::state::registry_locale(lang));
        }
        for id in self.entries.keys().cloned().collect::<Vec<_>>() {
            self.render_timeline(&id, true);
        }
        self.render_all_panels(RenderScope::All);
        self.render_all_row_badges(true);
        self.render_all_composers(true);
        self.render_all_file_panels(true);
        self.emit_snapshot();
    }

    fn process_command(&mut self, command: PluginPanelCommand) {
        match command {
            PluginPanelCommand::TimelineRows(rows) => {
                self.requested_rows = rows;
                for id in self.entries.keys().cloned().collect::<Vec<_>>() {
                    self.render_timeline(&id, false);
                }
                self.emit_snapshot();
            }
            PluginPanelCommand::TransformTimeline(request) => self.transform_timeline(*request),
            PluginPanelCommand::PluginsReplaced(plugins) => self.replace_plugins(plugins),
            PluginPanelCommand::SetPluginApprovals { allowed, bypass } => {
                if self.approved_plugins != allowed || self.bypass_approvals != bypass {
                    self.approved_plugins = allowed;
                    self.bypass_approvals = bypass;
                    self.reconcile_plugins();
                }
            }
            PluginPanelCommand::PluginActionFinished {
                plugin_id,
                action,
                outcome,
            } => {
                if matches!(outcome, PluginActionOutcome::Succeeded) {
                    // The following list/catalog refresh will supply the new bundle.
                    if matches!(action, PluginActionKind::Reload | PluginActionKind::Disable)
                        && let Some(entry) = self.entries.get_mut(&plugin_id)
                    {
                        entry.pending_start = None;
                    }
                    if action == PluginActionKind::Reload {
                        self.restart_pending.insert(plugin_id);
                    }
                }
            }
            PluginPanelCommand::CatalogLoaded(entries) => self.catalog_loaded(entries),
            PluginPanelCommand::CatalogFailed { code, message } => {
                self.catalog_in_flight = false;
                let message = match code.filter(|code| !code.is_empty()) {
                    Some(code) => format!("{code}: {message}"),
                    None => message,
                };
                if self.catalog_stale {
                    self.catalog_stale = false;
                    self.request_catalog();
                } else {
                    self.mark_desired_error(trf(
                        self.lang.get(),
                        "プラグインカタログの取得に失敗しました: {0}",
                        &[&message],
                    ));
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::DirectoryChanged {
                panel_workspaces,
                workspace_ids,
                entities,
            } => {
                if let Some(entities) = entities {
                    self.replace_entities(Arc::unwrap_or_clone(entities));
                }
                let changed = {
                    let mut current = lock(&self.workspace_ids);
                    let changed = *current != workspace_ids;
                    *current = workspace_ids;
                    changed
                };
                self.replace_panel_workspaces(panel_workspaces);
                if changed && self.render_all_row_badges(false) {
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::TerminalsChanged(host, terminals) => {
                // It may come after they were given up.
                if !self.terminal_readers.is_empty()
                    && (host == self.server_id || self.terminal_hosts.contains(&host))
                {
                    self.terminals.insert(host, terminals);
                    self.replace_entities((*self.entities).clone());
                }
            }
            PluginPanelCommand::CompactChanged(compact) => {
                if self.compact != compact {
                    self.compact = compact;
                    self.render_all_panels(RenderScope::Navigation);
                    self.render_all_row_badges(true);
                    self.render_all_composers(true);
                    self.render_all_file_panels(true);
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::NavigationChanged {
                current_screen,
                sidebar_visible,
                hidden_items,
                sidebar_view,
            } => {
                if self.sidebar_view.selection != sidebar_view.selection {
                    let runtimes = self.entries.values().filter_map(|e| e.runtime.as_ref());
                    for runtime in runtimes {
                        let _ = runtime.set_sidebar_view(sidebar_view.selection.as_deref());
                    }
                }
                if self.current_screen != current_screen
                    || self.sidebar_visible != sidebar_visible
                    || self.hidden_items != hidden_items
                    || self.sidebar_view != sidebar_view
                {
                    self.sidebar_view = sidebar_view;
                    self.hidden_items = hidden_items;
                    self.current_screen = current_screen;
                    self.sidebar_visible = sidebar_visible;
                    self.render_all_panels(RenderScope::Navigation);
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::WorkspaceChanged {
                theme,
                host_label,
                workspace_id,
                workspace_name,
                open_panels,
            } => {
                let mut input = PanelRenderInput::new(workspace_id, workspace_name);
                input.host_id.clone_from(&self.server_id);
                input.host_label = host_label;
                input.theme = theme.panel_theme();
                if self.workspace_input.as_ref() != Some(&input) || self.open_panels != open_panels
                {
                    // Badges know their own workspace; only the theme and host label reach them.
                    let restyled = self.workspace_input.as_ref().is_none_or(|old| {
                        old.theme != input.theme || old.host_label != input.host_label
                    });
                    let previous = std::mem::replace(&mut self.open_panels, open_panels);
                    if let Some(old) = &self.workspace_input
                        && old.workspace_id == input.workspace_id
                    {
                        let closed = previous.difference(&self.open_panels);
                        for (plugin, target, location) in closed {
                            // The Explorer hides panels it keeps, and says when it closes one.
                            if location == "workspace" {
                                let tab = panel_tab(target, location, &old.workspace_id);
                                let key = tab_state_key(&self.server_id, plugin, &tab);
                                lock(&self.settings).forget(&key);
                            }
                        }
                    }
                    self.workspace_input = Some(input);
                    self.render_all_panels(RenderScope::All);
                    if restyled {
                        self.render_all_row_badges(true);
                        self.render_all_composers(true);
                        self.render_all_file_panels(true);
                    }
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::PanelTabClosed { plugin_id, tab } => {
                let key = tab_state_key(&self.server_id, &plugin_id, &tab);
                lock(&self.settings).forget(&key);
            }
            PluginPanelCommand::CloseSidebarPopover { plugin_id } => {
                if self.set_sidebar_popover(&plugin_id, None) {
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::DispatchUiEvent {
                plugin_id,
                panel_id,
                revision,
                handler_id,
                payload,
            } => self.dispatch_ui_event(&plugin_id, &panel_id, revision, handler_id, payload),
            PluginPanelCommand::RunCommand {
                plugin_id,
                command,
                target,
            } => {
                if let Some(entry) = self.entries.get_mut(&plugin_id)
                    && let Some(runtime) = &entry.runtime
                {
                    let taken = match &command {
                        PluginCommandRef::Item(id) => runtime
                            .select_command_center_item(id, &target)
                            .map(|()| true),
                        // The runtime reports a failure as `ComposerPillFailed`.
                        PluginCommandRef::Slash { name, args } => {
                            let _ = runtime.run_slash_command(name, args, &target);
                            Ok(true)
                        }
                        PluginCommandRef::Action { id, surfaces, .. } => {
                            runtime.run_action(id, surfaces, &target)
                        }
                    };
                    match taken {
                        Ok(true) => {}
                        Ok(false) => {
                            if let PluginCommandRef::Action { run_id, .. } = command {
                                let declined = BridgeEvent::PluginActionDeclined(run_id);
                                let _ = emit(&self.events, &self.waker, declined);
                            }
                        }
                        Err(error) => {
                            entry.error = Some(trf(
                                self.lang.get(),
                                "プラグインのコマンド実行に失敗しました: {0}",
                                &[&error.to_string()],
                            ));
                            self.emit_snapshot();
                        }
                    }
                }
            }
            PluginPanelCommand::OpenNotification { plugin_id, opened } => {
                let id = opened.notification_id.clone();
                let entry = self.entries.get(&plugin_id);
                let runtime = entry.and_then(|entry| entry.runtime.as_ref());
                if !runtime.is_some_and(|runtime| runtime.open_notification(opened).is_ok()) {
                    self.notification_opened(plugin_id, id, false);
                }
            }
            PluginPanelCommand::PressComposerPill {
                plugin_id,
                pill_key,
                path,
            } => self.press_composer_pill(&plugin_id, &pill_key, &path),
            PluginPanelCommand::HtmlFrame {
                plugin_id,
                frame,
                event,
            } => {
                let entry = self.entries.get(&plugin_id);
                if let Some(runtime) = entry.and_then(|entry| entry.runtime.as_ref()) {
                    let _ = runtime.html_frame_event(frame, event);
                }
            }
            PluginPanelCommand::ComposerChanged(mount) => {
                if self.composer != mount {
                    let left = self.composer.workspace_id != mount.workspace_id;
                    let moved = left || self.composer.agent_id != mount.agent_id;
                    let old = std::mem::replace(&mut self.composer, mount);
                    if old.states != self.composer.states {
                        for (plugin_id, entry) in &self.entries {
                            entry.publish_composers(plugin_id, &self.composer);
                        }
                        // What a component draws of them comes with its own render.
                        let states = self.composer.states.clone();
                        if (ComposerMount { states, ..old }) == self.composer {
                            return;
                        }
                    }
                    if moved {
                        for entry in self.entries.values_mut() {
                            // What is drawn for an agent of its own stays while that is on
                            // screen, and header buttons for all agents of their workspace.
                            entry.unmount_composer(|surface| {
                                !left
                                    && matches!(
                                        surface,
                                        ComposerSurface::Item { .. }
                                            | ComposerSurface::Icon { .. }
                                            | ComposerSurface::MenuIcon { .. }
                                            | ComposerSurface::PillPopover { .. }
                                            | ComposerSurface::ChatFooter { .. }
                                    )
                            });
                        }
                    }
                    self.render_all_composers(false);
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::FilePanelsChanged(mounts) => {
                if self.file_panels != mounts {
                    let old = std::mem::replace(&mut self.file_panels, mounts);
                    self.follow_file_tabs(&old.tabs);
                    self.render_all_file_panels(false);
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::SettingsChanged {
                plugin_id,
                settings_id,
            } => {
                // Re-rendered trees arrive through `drain_runtime_events`.
                if let Some(runtime) = self
                    .entries
                    .get(&plugin_id)
                    .and_then(|entry| entry.runtime.as_ref())
                {
                    let _ = runtime.notify_settings_changed(&settings_id);
                }
            }
            PluginPanelCommand::Shutdown => {}
        }
    }

    fn desired_plugin_ids(&self) -> Vec<String> {
        self.plugins
            .values()
            .filter(|plugin| {
                plugin.enabled
                    && plugin.status == PluginStatus::Running
                    && (self.bypass_approvals
                        || self.approved_plugins.contains(&plugin.id)
                        || self.incompatible_plugins.contains(&plugin.id))
            })
            .map(|plugin| plugin.id.clone())
            .collect()
    }

    fn replace_plugins(&mut self, plugins: Vec<PluginInstallation>) {
        self.plugins = plugins
            .into_iter()
            .map(|plugin| (plugin.id.clone(), plugin))
            .collect();
        self.reconcile_plugins();
    }

    fn sync_entries(&mut self) {
        let desired = self
            .desired_plugin_ids()
            .into_iter()
            .collect::<BTreeSet<_>>();
        let removed = self
            .entries
            .keys()
            .filter(|plugin_id| !desired.contains(*plugin_id))
            .cloned()
            .collect::<Vec<_>>();
        for plugin_id in removed {
            self.stop_runtime(&plugin_id);
            self.entries.remove(&plugin_id);
            self.restart_pending.remove(&plugin_id);
        }
        for plugin_id in &desired {
            self.entries
                .entry(plugin_id.clone())
                .or_insert_with(RuntimeEntry::empty);
        }
    }

    fn reconcile_plugins(&mut self) {
        self.sync_entries();
        // Even before approval, settings needs the catalog to identify client plugins.
        if self.plugins.is_empty() && self.catalog_cache.is_empty() && !self.catalog_in_flight {
            self.emit_snapshot();
            return;
        }
        self.request_catalog();
        self.emit_snapshot();
    }

    fn request_catalog(&mut self) {
        if self.catalog_in_flight {
            self.catalog_stale = true;
            return;
        }
        self.fetch_catalog(false);
    }

    fn fetch_catalog(&mut self, retry: bool) {
        self.catalog_retry = retry;
        let cached = if retry {
            Vec::new()
        } else {
            self.catalog_cache.advertised()
        };
        if self
            .control_commands
            .try_send(ControlCommand::FetchPluginCatalog {
                cached_client_bundles: cached,
            })
            .is_ok()
        {
            self.catalog_in_flight = true;
        } else {
            self.mark_desired_error(
                tr(
                    self.lang.get(),
                    "デーモンのキューにプラグインカタログの取得要求を追加できませんでした",
                )
                .to_owned(),
            );
        }
    }

    fn catalog_loaded(&mut self, mut catalog: Vec<PluginCatalogEntry>) {
        let lang = self.lang.get();
        self.catalog_in_flight = false;
        if self.catalog_stale {
            self.catalog_stale = false;
            self.request_catalog();
            return;
        }

        if !self.catalog_cache.reconcile(&mut catalog) && !self.catalog_retry {
            self.fetch_catalog(true);
            return;
        }
        // Only compatible client plugins ask for approval, as upstream does.
        // Hash-only responses can resolve to either an empty or a real client bundle.
        let mut clients = BTreeSet::new();
        self.incompatible_plugins.clear();
        for entry in &catalog {
            if entry.client_bundle.as_deref().is_none_or(str::is_empty) {
                continue;
            }
            let id = entry.id.as_str();
            if check_app_requirements(lang, id, entry.requirements.as_ref()).is_ok() {
                clients.insert(id.to_owned());
            } else {
                self.incompatible_plugins.insert(id.to_owned());
            }
        }
        self.sync_entries();
        let _ = emit(
            &self.events,
            &self.waker,
            BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(clients)),
        );
        let catalog = catalog
            .into_iter()
            .map(|entry| (entry.id.as_str().to_owned(), entry))
            .collect::<BTreeMap<_, _>>();
        for plugin_id in self.desired_plugin_ids() {
            let Some(catalog_entry) = catalog.get(&plugin_id) else {
                if let Some(entry) = self.stop_runtime(&plugin_id) {
                    entry.error = Some(
                        tr(lang, "実行中のプラグインがデーモンのカタログにありません").to_owned(),
                    );
                }
                continue;
            };
            self.reconcile_catalog_entry(&plugin_id, catalog_entry);
            if let Some(entry) = self.entries.get_mut(&plugin_id) {
                entry.known = true;
            }
        }
        self.emit_snapshot();
    }

    fn reconcile_catalog_entry(&mut self, plugin_id: &str, catalog_entry: &PluginCatalogEntry) {
        let lang = self.lang.get();
        let hash = catalog_entry.client_bundle_hash.clone();
        let force_restart = self.restart_pending.remove(plugin_id);
        if let (Some(expected), Some(raw)) = (&hash, &catalog_entry.client_bundle)
            && crate::plugin_bundle_cache::digest(raw) != *expected
        {
            if let Some(entry) = self.stop_runtime(plugin_id) {
                entry.bundle_hash = None;
                entry.error = Some(
                    tr(
                        lang,
                        "プラグインのクライアントバンドルの SHA-256 が一致しません",
                    )
                    .into(),
                );
            }
            return;
        }
        // An omitted bundle can refer to a cached client. Only an explicit empty
        // bundle means the plugin is server-only.
        if catalog_entry.client_bundle.as_deref() == Some("") {
            if let Some(entry) = self.stop_runtime(plugin_id) {
                entry.bundle_hash = hash;
                entry.error = None;
            }
            return;
        }
        if let Err(message) =
            check_app_requirements(lang, plugin_id, catalog_entry.requirements.as_ref())
        {
            if let Some(entry) = self.stop_runtime(plugin_id) {
                entry.bundle_hash = hash;
                entry.error = Some(message);
            }
            return;
        }
        let unchanged_running = self.entries.get(plugin_id).is_some_and(|entry| {
            entry.runtime.is_some() && hash.is_some() && entry.bundle_hash == hash && !force_restart
        });
        if unchanged_running {
            return;
        }

        let bundle = match catalog_entry
            .client_bundle
            .as_deref()
            .ok_or_else(|| {
                tr(lang, "カタログ全体を要求しましたが、デーモンの応答にプラグインのクライアントバンドルが含まれていません")
                    .to_owned()
            })
            .and_then(ClientPluginBundle::from_catalog_source)
            .map(|client| ClientPluginBundle {
                plugin_id: plugin_id.to_owned(),
                client,
            }) {
            Ok(bundle) => bundle,
            Err(message) => {
                if let Some(entry) = self.stop_runtime(plugin_id) {
                    entry.bundle_hash = hash;
                    entry.error = Some(message);
                }
                return;
            }
        };

        if let Some(entry) = self.stop_runtime(plugin_id) {
            entry.bundle_hash = hash;
            entry.error = None;
            entry.pending_start = Some(bundle);
            self.start_pending_runtime(plugin_id);
        }
    }

    fn stop_runtime(&mut self, plugin_id: &str) -> Option<&mut RuntimeEntry> {
        self.forget_terminal_reader(plugin_id);
        let entry = self.entries.get_mut(plugin_id)?;
        entry.pending_start = None;
        entry.host = None;
        entry.timeline.clear();
        entry.panels.clear();
        entry.active_panel_instances.clear();
        entry.sidebar_popover = None;
        entry.row_badges.clear();
        entry.composer.clear();
        entry.file_panels.clear();
        entry.composer_pills.clear();
        entry.has_pills = false;
        if let Some(runtime) = entry.runtime.take() {
            entry.last_shutdown_cleanup_invoked = false;
            self.pending_shutdowns
                .insert(plugin_id.to_owned(), PendingShutdown::spawn(runtime));
        }
        Some(entry)
    }

    fn poll_shutdowns(&mut self) {
        let mut completed = Vec::new();
        let mut changed = false;
        self.pending_shutdowns.retain(|plugin_id, shutdown| {
            let previous_issue = shutdown.issue;
            if let Some(outcome) = shutdown.poll() {
                completed.push((plugin_id.clone(), outcome));
                return false;
            }
            changed |= previous_issue != shutdown.issue;
            true
        });
        for (plugin_id, outcome) in completed {
            if let Some(entry) = self.entries.get_mut(&plugin_id) {
                entry.last_shutdown_cleanup_invoked = outcome.cleanup_invoked;
                let cleanup_error = if outcome.cleanup_invoked {
                    outcome.error.clone()
                } else {
                    None
                };
                if entry.details.cleanup_error != cleanup_error {
                    entry.details.cleanup_error = cleanup_error;
                    self.pending_details.publish(
                        &plugin_id,
                        &entry.details,
                        &self.events,
                        &self.waker,
                    );
                }
                if entry.error.is_none() {
                    entry.error = outcome.error.map(|error| {
                        let lang = self.lang.get();
                        let reason = if outcome.cleanup_invoked {
                            "プラグインのクリーンアップに失敗しました: {0}"
                        } else {
                            "プラグインランタイムの終了に失敗しました: {0}"
                        };
                        previous_cleanup_issue(lang, &trf(lang, reason, &[&error]))
                    });
                }
                self.start_pending_runtime(&plugin_id);
                changed = true;
            }
        }
        if changed {
            self.emit_snapshot();
        }
    }

    fn start_pending_runtime(&mut self, plugin_id: &str) {
        if self.pending_shutdowns.contains_key(plugin_id) {
            return;
        }
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(bundle) = entry.pending_start.take() else {
            return;
        };
        let mut host = DesktopPluginHost::new(
            self.server_id.clone(),
            self.workspace_ids.clone(),
            self.settings.clone(),
            plugin_id.to_owned(),
            self.control_commands.clone(),
        );
        host.ui = Some((self.events.clone(), self.waker.clone()));
        host.timelines = self.timelines.clone();
        host.lang = self.lang.get();
        host.entities = self.entities.clone();
        let host = Arc::new(host);
        let runtime = match PluginUiRuntime::start_bundle_with_host(bundle, host.clone()) {
            Ok(runtime) => runtime,
            Err(error) => {
                entry.error = Some(trf(
                    self.lang.get(),
                    "プラグインのクライアントランタイムの起動に失敗しました: {0}",
                    &[&error.to_string()],
                ));
                return;
            }
        };
        let _ = runtime.set_sidebar_view(self.sidebar_view.selection.as_deref());
        entry.host = Some(host);
        entry.runtime = Some(runtime);
        entry.publish_composers(plugin_id, &self.composer);
        self.render_timeline(plugin_id, false);
        self.render_entry_panels(plugin_id, RenderScope::All);
        self.render_row_badges(plugin_id, true);
        self.render_composer(plugin_id, true);
        self.render_file_panels(plugin_id, true);
    }

    fn transform_timeline(&mut self, request: crate::timeline_transform::TransformRequest) {
        // The view asks again as soon as the language changes.
        self.follow_language();
        let plugins = self.entries.iter().filter_map(|(id, entry)| {
            let contributions = entry.runtime.as_ref()?.contributions();
            Some((id.as_str(), contributions.timeline_transformers))
        });
        let ask = |id: &str, items| {
            let runtime = self.entries[id].runtime.as_ref();
            let answers = runtime.and_then(|runtime| runtime.transform_timeline(items).ok());
            answers.unwrap_or_default()
        };
        let rows = crate::timeline_transform::TransformedRows::new(request, plugins, ask);
        let event = BridgeEvent::TimelineTransformed(Box::new(rows));
        let _ = emit(&self.events, &self.waker, event);
    }

    /// Rows whose input did not change are drawn again only with `refresh`.
    fn render_timeline(&mut self, plugin_id: &str, refresh: bool) {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = &entry.runtime else {
            return;
        };
        let renderers = runtime.contributions().timeline_renderers;
        let mut old = std::mem::take(&mut entry.timeline);
        for (key, input) in &self.requested_rows {
            if key.server != self.server_id || key.plugin != plugin_id {
                continue;
            }
            let Some(version) = input.version() else {
                continue;
            };
            if !renderers
                .iter()
                .any(|r| r.kind == input.item.kind && r.version == version)
            {
                continue;
            }
            if !refresh
                && let Some(previous) = old.get(key)
                && previous.input == *input
            {
                entry.timeline.insert(key.clone(), old.remove(key).unwrap());
                continue;
            }
            let tree = runtime
                .render_timeline_item(input.render_input(key, version))
                .ok()
                .flatten()
                .map(Arc::new);
            // The runtime reuses the hook instance across data and theme updates.
            if let Some(next) = &tree
                && old
                    .get(key)
                    .and_then(|row| row.tree.as_ref())
                    .is_some_and(|prev| prev.instance_id == next.instance_id)
            {
                old.remove(key);
            }
            entry.timeline.insert(
                key.clone(),
                PluginRowSnapshot {
                    input: input.clone(),
                    tree,
                },
            );
        }
        for row in old.into_values() {
            if let Some(tree) = row.tree {
                let _ = runtime.unmount_workspace_panel(tree.instance_id);
            }
        }
    }

    fn render_all_panels(&mut self, scope: RenderScope) {
        let plugin_ids = self.entries.keys().cloned().collect::<Vec<_>>();
        for plugin_id in plugin_ids {
            self.render_entry_panels(&plugin_id, scope);
        }
    }

    fn render_all_row_badges(&mut self, refresh: bool) -> bool {
        let plugin_ids = self.entries.keys().cloned().collect::<Vec<_>>();
        let mut changed = false;
        for plugin_id in plugin_ids {
            changed |= self.render_row_badges(&plugin_id, refresh);
        }
        changed
    }

    /// Mounts every row badge item once per workspace of this host. Rows already mounted render
    /// again only when `refresh` says their input or component may have changed.
    fn render_row_badges(&mut self, plugin_id: &str, refresh: bool) -> bool {
        let mut base = self
            .workspace_input
            .clone()
            .unwrap_or_else(|| PanelRenderInput::new("", ""));
        base.host_id.clone_from(&self.server_id);
        base.workspace_name.clear();
        base.location = "sidebar".into();
        base.layout.compact = self.compact;
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return false;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return false;
        };
        let items = runtime.contributions().workspace_row_badge_items;
        if items.is_empty() && entry.row_badges.is_empty() {
            return false;
        }
        let workspaces = lock(&self.workspace_ids).clone();
        let mut changed = false;
        entry.row_badges.retain(|(item, workspace), tree| {
            let kept = items.iter().any(|i| i.id == *item) && workspaces.contains(workspace);
            if !kept {
                changed = true;
                if let Some(tree) = tree {
                    let _ = runtime.unmount_workspace_panel(tree.instance_id);
                }
            }
            kept
        });
        for item in &items {
            for workspace in &workspaces {
                let key = (item.id.clone(), workspace.clone());
                let mounted = entry.row_badges.get(&key);
                if mounted.is_some() && !refresh {
                    continue;
                }
                let mut input = base.clone();
                input.workspace_id.clone_from(workspace);
                let tree = match runtime.render_workspace_row_badge_item(&item.id, input) {
                    Ok(tree) => Some(Arc::new(tree)),
                    Err(_) => {
                        // The runtime recorded the diagnostic. The row itself shows nothing.
                        if let Some(Some(old)) = mounted {
                            let _ = runtime.unmount_workspace_panel(old.instance_id);
                        }
                        None
                    }
                };
                entry.row_badges.insert(key, tree);
                changed = true;
            }
        }
        changed
    }

    fn render_all_composers(&mut self, refresh: bool) {
        for plugin_id in self.entries.keys().cloned().collect::<Vec<_>>() {
            self.render_composer(&plugin_id, refresh);
        }
    }

    /// Mounts what one plugin draws above the visible composers: its pill items, the component
    /// icons of its pills there, and its open popover. Surfaces already mounted render again
    /// only with `refresh`. Returns whether the snapshot changed.
    fn render_composer(&mut self, plugin_id: &str, refresh: bool) -> bool {
        let mount = &self.composer;
        let mut input = self
            .workspace_input
            .clone()
            .unwrap_or_else(|| PanelRenderInput::new("", ""));
        input.host_id.clone_from(&self.server_id);
        input.workspace_id.clone_from(&mount.workspace_id);
        input.workspace_name.clear();
        input.agent_id.clone_from(&mount.agent_id);
        input.layout.compact = self.compact;
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return false;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return false;
        };
        let contributions = runtime.contributions();
        let mut pills = contributions.composer_pills;
        let has_pills = !pills.is_empty();
        pills.retain(|pill| {
            pill.workspace_id == mount.workspace_id
                && pill
                    .agent()
                    .is_none_or(|agent| mount.chats.iter().any(|chat| chat == agent))
        });
        // An item must be mounted before the popover it opened: `ComposerSurface` orders so.
        let mut wanted = BTreeSet::new();
        if let Some(composer) = &mount.toolbar {
            let items = contributions.composer_items.into_iter();
            wanted.extend(items.map(|id| ComposerSurface::Toolbar {
                id,
                composer: composer.clone(),
            }));
        }
        if let Some(target) = &mount.new_workspace {
            let items = contributions.new_workspace_items.into_iter();
            wanted.extend(items.map(|id| ComposerSurface::NewWorkspace {
                id,
                target: target.clone(),
            }));
        }
        for agent in &mount.chats {
            let items = contributions.composer_pill_items.iter();
            wanted.extend(items.map(|item| ComposerSurface::Item {
                id: item.id.clone(),
                agent: agent.clone(),
            }));
            let footers = contributions.chat_footer_items.iter();
            wanted.extend(footers.map(|id| ComposerSurface::ChatFooter {
                id: id.clone(),
                agent: agent.clone(),
            }));
        }
        wanted.extend(
            pills
                .iter()
                .filter(|pill| pill.component_icon && !pill.hidden)
                .map(|pill| ComposerSurface::Icon {
                    key: pill.key.clone(),
                }),
        );
        if let Some((plugin, ComposerSurface::PillPopover { key, path })) = &mount.menu
            && plugin == plugin_id
            && let Some(pill) = pills.iter().find(|pill| pill.key == *key && !pill.hidden)
        {
            let icons = plugin_composer::menu_icons(&pill.behavior, path);
            wanted.extend(icons.into_iter().map(|path| ComposerSurface::MenuIcon {
                key: key.clone(),
                path,
            }));
        }
        wanted.extend(
            mount
                .popover
                .iter()
                .filter(|(plugin, _)| plugin == plugin_id)
                .map(|(_, surface)| surface.clone()),
        );
        let owner = |pill: &ComposerPillContribution| pill.agent().map(str::to_owned);
        let agents = pills.iter().map(|pill| (pill.key.clone(), owner(pill)));
        let agents: BTreeMap<String, Option<String>> = agents.collect();
        let mut changed = entry.composer_pills != pills || entry.has_pills != has_pills;
        entry.has_pills = has_pills;
        let old = std::mem::replace(&mut entry.composer_pills, pills);
        let pills = entry.composer_pills.iter();
        let new_icons: BTreeSet<String> = pills
            .filter(|pill| {
                old.iter()
                    .any(|old| old.key == pill.key && old.icon_revision != pill.icon_revision)
            })
            .map(|pill| pill.key.clone())
            .collect();
        changed |= entry.unmount_composer(|surface| {
            let replaced =
                matches!(surface, ComposerSurface::Icon { key } | ComposerSurface::MenuIcon { key, .. } if new_icons.contains(key));
            wanted.contains(surface) && !replaced
        });
        let Some(runtime) = entry.runtime.as_ref() else {
            return changed;
        };
        for surface in wanted {
            if entry.composer.contains_key(&surface) && !refresh {
                continue;
            }
            let mut input = input.clone();
            match &surface {
                ComposerSurface::Icon { key }
                | ComposerSurface::MenuIcon { key, .. }
                | ComposerSurface::PillPopover { key, .. } => {
                    if let Some(agent) = agents.get(key) {
                        input.agent_id.clone_from(agent);
                    }
                }
                ComposerSurface::Item { agent, .. } | ComposerSurface::ChatFooter { agent, .. } => {
                    input.agent_id = Some(agent.clone());
                }
                _ => {}
            }
            let drawn = runtime
                .render_composer_surface(&surface, input)
                .map(Arc::new)
                .map_err(|error| error.to_string());
            if drawn.is_err()
                && let Some(Ok(old)) = entry.composer.get(&surface)
            {
                let _ = runtime.unmount_workspace_panel(old.instance_id);
            }
            entry.composer.insert(surface, drawn);
            changed = true;
        }
        changed
    }

    /// The state of a panel goes with its tab: it moves when the file is renamed, also while
    /// another panel shows it or none was shown yet, and is dropped when the tab closes.
    fn follow_file_tabs(&self, old: &BTreeMap<String, (String, String)>) {
        let mut settings = lock(&self.settings);
        let mut moves = Vec::new();
        for (id, tab) in old {
            let new = self.file_panels.tabs.get(id);
            if new == Some(tab) {
                continue;
            }
            for (key, parts) in file_state_keys(&settings, &self.server_id, tab) {
                if let Some((_, path)) = new
                    && let Some(value) = settings.get(&key).cloned()
                {
                    moves.push((moved_file_state(parts, path), value));
                }
                settings.forget(&key);
            }
        }
        for (key, value) in moves {
            if let Err(error) = settings.save_device_setting(key, value) {
                eprintln!("paseo-desktop: cannot save the state of a plugin's tab: {error}");
            }
        }
    }

    fn render_all_file_panels(&mut self, refresh: bool) {
        for plugin_id in self.entries.keys().cloned().collect::<Vec<_>>() {
            self.render_file_panels(&plugin_id, refresh);
        }
    }

    /// Mounts one plugin's file panels, one instance per tab. A tab keeps its instance while it
    /// is hidden, and renders again when the file is opened at another line, or with `refresh`.
    fn render_file_panels(&mut self, plugin_id: &str, refresh: bool) {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        let wanted = self
            .file_panels
            .panels
            .iter()
            .filter(|mount| mount.plugin_id == plugin_id)
            .map(|mount| (mount.key(), mount))
            .collect::<BTreeMap<_, _>>();
        entry.file_panels.retain(|key, panel| {
            let kept = wanted.contains_key(key);
            let closed = !self.file_panels.tabs.contains_key(&key.1);
            if !kept && let Ok(tree) = &panel.tree {
                let _ = if closed {
                    runtime.close_file_panel(tree.instance_id)
                } else {
                    runtime.unmount_workspace_panel(tree.instance_id)
                };
            }
            kept
        });
        let base = self.workspace_input.as_ref();
        for (key, mount) in wanted {
            let drawn = entry.file_panels.get(&key);
            if drawn.is_some_and(|drawn| drawn.mount == *mount) && !refresh {
                continue;
            }
            let (id, name) = (&mount.workspace_id, &mount.workspace_name);
            let mut input = PanelRenderInput::new(id.as_str(), name.as_str());
            if let Some(base) = base {
                input.host_label.clone_from(&base.host_label);
                input.theme = base.theme.clone();
            }
            input.host_id.clone_from(&self.server_id);
            input.layout.compact = self.compact;
            input.file = Some(mount.input.clone());
            let state_key = tab_state_key(&self.server_id, plugin_id, &file_panel_tab(mount));
            input.tab_state = lock(&self.settings).get(&state_key).cloned();
            let tree = runtime
                .render_file_panel(&mount.panel_id, input)
                .map(Arc::new)
                .map_err(|error| error.to_string());
            if tree.is_err()
                && let Some(Ok(old)) = drawn.map(|drawn| &drawn.tree)
            {
                let _ = runtime.unmount_workspace_panel(old.instance_id);
            }
            let mount = mount.clone();
            entry
                .file_panels
                .insert(key, DrawnFilePanel { mount, tree });
        }
    }

    fn render_entry_panels(&mut self, plugin_id: &str, scope: RenderScope) {
        let input = self.workspace_input.clone().unwrap_or_else(|| {
            let mut input = PanelRenderInput::new("", "");
            input.host_id.clone_from(&self.server_id);
            input
        });
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        let registered = runtime.contributions();
        // One supervisor serves one daemon. Only the owning plugin sees its route.
        let route = self.current_screen.as_ref().filter(|route| {
            route.plugin_id == plugin_id
                && registered
                    .screens
                    .iter()
                    .any(|screen| screen.id == route.screen_id)
        });
        let mut contributions = registered.workspace_panels;
        contributions.extend(registered.screens.into_iter().map(|screen| {
            let title = screen
                .title
                .or_else(|| {
                    let route = route.filter(|r| r.screen_id == screen.id)?;
                    runtime
                        .resolve_screen_title(&screen.id, route.params.clone())
                        .ok()
                })
                .unwrap_or_else(|| screen.id.clone());
            surface(&screen.id, title, "screen")
        }));
        // Keep registrations in snapshots while hidden so the view can request a remount.
        contributions.extend(
            registered
                .sidebar_header_items
                .into_iter()
                .map(|item| surface(&item.id, item.title, "sidebar")),
        );
        contributions.extend(registered.sidebar_footer_items.into_iter().map(|item| {
            let location = if item.icon {
                "sidebarFooterIcon"
            } else {
                "sidebarFooter"
            };
            surface(&item.id, item.title, location)
        }));
        contributions.extend(registered.sidebar_views.into_iter().map(|view| {
            let id = plugin_sidebar_view::panel_id(&view.id);
            surface(&id, view.title, SIDEBAR_VIEW)
        }));
        contributions.extend(registered.settings_screens.into_iter().map(|screen| {
            paseo_plugin_ui::WorkspacePanelContribution {
                id: screen.id,
                title: screen.title,
                icon: screen.icon,
                locations: vec!["settings".into()],
                context: "settings".into(),
                min_width: None,
            }
        }));
        // Workspace registrations also supply the parameterless launchers. Agent
        // registrations have no such placeholder: only materialize requested targets.
        let mut targets = BTreeMap::new();
        for contribution in &contributions {
            for location in &contribution.locations {
                if contribution.context == "agent" {
                    for (plugin, target, requested_location) in &self.open_panels {
                        if plugin == plugin_id
                            && target.panel_id == contribution.id
                            && target.agent_id.is_some()
                            && requested_location == location
                        {
                            targets.insert((target.clone(), location.clone()), contribution);
                        }
                    }
                } else {
                    targets.insert(
                        (contribution.id.as_str().into(), location.clone()),
                        contribution,
                    );
                }
            }
        }
        let popover = entry.sidebar_popover.and_then(|owner| {
            let mut mounted = entry.active_panel_instances.iter();
            let ((item, location), _) = mounted.find(|(_, active)| active.instance_id == owner)?;
            let key = (item.clone(), location.clone());
            let title = targets.get(&key)?.title.clone();
            Some((
                key,
                surface(
                    &popover_id(location, &item.panel_id),
                    title,
                    SIDEBAR_POPOVER,
                ),
            ))
        });
        if popover.is_none() {
            entry.sidebar_popover = None;
        }
        if let Some((_, contribution)) = &popover {
            let key = (contribution.id.as_str().into(), SIDEBAR_POPOVER.into());
            targets.insert(key, contribution);
        }
        let requested = |(target, location): &(PluginPanelTarget, String)| match location.as_str() {
            SIDEBAR_POPOVER => popover.as_ref().is_some_and(|((item, location), _)| {
                let key = format!("plugin:{plugin_id}:{}", item.panel_id);
                self.sidebar_visible && !self.hidden_items.contains(&(location != "sidebar", key))
            }),
            SIDEBAR_VIEW => {
                let shown = plugin_sidebar_view::selection_of(plugin_id, &target.panel_id);
                self.sidebar_visible
                    && self.sidebar_view.drawn_by.is_none()
                    && self.sidebar_view.selection == Some(shown)
            }
            location if is_sidebar(location) => {
                let key = format!("plugin:{plugin_id}:{}", target.panel_id);
                self.sidebar_visible && !self.hidden_items.contains(&(location != "sidebar", key))
            }
            "screen" => route.is_some_and(|r| r.screen_id == target.panel_id),
            _ => {
                self.open_panels
                    .contains(&(plugin_id.to_owned(), target.clone(), location.clone()))
                    && target
                        .agent_id
                        .as_deref()
                        .is_none_or(|id| self.panel_workspaces.get(id) == Some(&input.workspace_id))
            }
        };
        entry.panels.retain(|key, _| targets.contains_key(key));
        entry.active_panel_instances.retain(|key, active| {
            if (matches!(key.1.as_str(), "settings" | "screen")
                || is_sidebar(&key.1)
                || active.workspace_id == input.workspace_id)
                && targets.contains_key(key)
                && requested(key)
            {
                return true;
            }
            let _ = match key.1.as_str() {
                "screen" => runtime.unmount_screen(active.instance_id),
                location if is_sidebar(location) => {
                    runtime.unmount_sidebar_item(active.instance_id)
                }
                _ => runtime.unmount_workspace_panel(active.instance_id),
            };
            false
        });
        for (key, contribution) in targets {
            let (target, location) = &key;
            // A sidebar visibility change must not invalidate unrelated panel handlers.
            if matches!(scope, RenderScope::Navigation)
                && !(location == "screen" || is_sidebar(location))
            {
                continue;
            }
            let mut input = input.clone();
            if matches!(location.as_str(), "settings" | "screen") || is_sidebar(location) {
                input.workspace_id.clear();
                input.workspace_name.clear();
            }
            if location == "screen" || is_sidebar(location) {
                input.layout.compact = self.compact;
            }
            input.location.clone_from(location);
            input.agent_id.clone_from(&target.agent_id);
            if location == SIDEBAR_VIEW {
                let on_screen = &self.sidebar_view;
                input.shown_host_id.clone_from(&on_screen.server_id);
                input.workspace_id.clone_from(&on_screen.workspace_id);
                input.agent_id.clone_from(&on_screen.agent_id);
            }
            let panel =
                entry
                    .panels
                    .entry(key.clone())
                    .or_insert_with(|| PluginWorkspacePanelSnapshot {
                        plugin_id: plugin_id.to_owned(),
                        location: location.clone(),
                        locations: contribution.locations.clone(),
                        panel_id: target.panel_id.clone(),
                        agent_id: target.agent_id.clone(),
                        workspace_id: input.workspace_id.clone(),
                        title: contribution.title.clone(),
                        modified: false,
                        min_width: contribution.min_width,
                        icon: contribution.icon.clone(),
                        tree: None,
                        error: None,
                    });
            panel.locations.clone_from(&contribution.locations);
            let active = entry.active_panel_instances.get(&key);
            let title = active.and_then(|active| active.title.as_ref());
            panel.title.clone_from(title.unwrap_or(&contribution.title));
            panel.modified = active.is_some_and(|active| active.modified);
            panel.min_width = contribution.min_width;
            panel.icon.clone_from(&contribution.icon);
            panel.workspace_id.clone_from(&input.workspace_id);
            if !entry.active_panel_instances.contains_key(&key) {
                panel.tree = None;
                panel.error = None;
            }
            if !requested(&key) {
                if target.agent_id.is_some() {
                    panel.error = Some(tr(self.lang.get(), "プラグインを利用できません").into());
                }
                continue;
            }
            let result = match (location.as_str(), entry.sidebar_popover) {
                (SIDEBAR_POPOVER, Some(owner)) => {
                    runtime.render_sidebar_popover(owner, input.clone())
                }
                (SIDEBAR_VIEW, _) => {
                    let id = target.panel_id.strip_prefix("view:").unwrap_or_default();
                    runtime.render_sidebar_view(id, input.clone())
                }
                (location, _) if is_sidebar(location) => {
                    input.current_screen = route.map(|r| (r.screen_id.clone(), r.params.clone()));
                    if location == "sidebar" {
                        runtime.render_sidebar_header_item(&target.panel_id, input.clone())
                    } else {
                        runtime.render_sidebar_footer_item(&target.panel_id, input.clone())
                    }
                }
                ("screen", _) => {
                    let Some(route) = route else { continue };
                    runtime.render_screen(&target.panel_id, route.params.clone(), input.clone())
                }
                ("settings", _) => runtime.render_settings_screen(&target.panel_id, input.clone()),
                _ => {
                    let tab = panel_tab(target, location, &input.workspace_id);
                    let key = tab_state_key(&self.server_id, plugin_id, &tab);
                    input.tab_state = lock(&self.settings).get(&key).cloned();
                    runtime.render_workspace_panel(&target.panel_id, input.clone())
                }
            };
            match result {
                Ok(tree) => {
                    let instance_id = tree.instance_id;
                    panel.tree = Some(tree);
                    panel.error = None;
                    let active = entry.active_panel_instances.entry(key).or_default();
                    if active.instance_id != instance_id {
                        *active = ActivePanelInstance {
                            instance_id,
                            ..Default::default()
                        };
                    }
                    active.workspace_id = input.workspace_id;
                }
                Err(error) => {
                    if location == "screen" || is_sidebar(location) {
                        panel.tree = None;
                        if let Some(active) = entry.active_panel_instances.remove(&key) {
                            let _ = if location == "screen" {
                                runtime.unmount_screen(active.instance_id)
                            } else {
                                runtime.unmount_sidebar_item(active.instance_id)
                            };
                        }
                    }
                    panel.error = Some(trf(
                        self.lang.get(),
                        "プラグインパネルの描画に失敗しました: {0}",
                        &[&error.to_string()],
                    ));
                }
            }
        }
    }

    fn dispatch_ui_event(
        &mut self,
        plugin_id: &str,
        panel_id: &str,
        revision: u64,
        handler_id: u64,
        payload: Option<Value>,
    ) {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        // A render can land between an event and its delivery: a pill's label ticks, a gesture
        // moves its card, a sidebar drains its startup contributions. The runtime keeps an
        // unchanged control's handler ID across renders, but never across remounts.
        let shown = |tree: &NeutralUiTree| revision <= tree.revision;
        if let Some(row) = entry.timeline.values_mut().find(|row| {
            row.tree.as_ref().is_some_and(|tree| {
                tree.panel_id == panel_id && shown(tree) && node_has_handler(&tree.root, handler_id)
            })
        }) {
            let revision = row.tree.as_ref().map_or(revision, |tree| tree.revision);
            if let Ok(tree) = runtime.dispatch_ui_event_with_payload(revision, handler_id, payload)
            {
                row.tree = Some(Arc::new(tree));
            }
            self.emit_snapshot();
            return;
        }
        if let Some(badge) = entry.row_badges.values_mut().flatten().find(|tree| {
            tree.panel_id == panel_id && shown(tree) && node_has_handler(&tree.root, handler_id)
        }) {
            let revision = badge.revision;
            if let Ok(tree) = runtime.dispatch_ui_event_with_payload(revision, handler_id, payload)
            {
                *badge = Arc::new(tree);
            }
            self.emit_snapshot();
            return;
        }
        if let Some(surface) = entry.composer.values_mut().flatten().find(|tree| {
            tree.panel_id == panel_id && shown(tree) && node_has_handler(&tree.root, handler_id)
        }) {
            let revision = surface.revision;
            if let Ok(tree) = runtime.dispatch_ui_event_with_payload(revision, handler_id, payload)
            {
                *surface = Arc::new(tree);
            }
            self.emit_snapshot();
            return;
        }
        let file_panels = entry.file_panels.values_mut();
        if let Some(tree) = file_panels
            .filter_map(|panel| panel.tree.as_mut().ok())
            .find(|tree| {
                tree.panel_id == panel_id && shown(tree) && node_has_handler(&tree.root, handler_id)
            })
        {
            let revision = tree.revision;
            if let Ok(next) = runtime.dispatch_ui_event_with_payload(revision, handler_id, payload)
            {
                *tree = Arc::new(next);
            }
            self.emit_snapshot();
            return;
        }
        // Resolve the ID only once.
        let Some((key, panel)) = entry.panels.iter_mut().find(|(_, panel)| {
            panel.panel_id == panel_id
                && panel
                    .tree
                    .as_ref()
                    .is_some_and(|tree| shown(tree) && node_has_handler(&tree.root, handler_id))
        }) else {
            return;
        };
        let Some(active_instance) = entry
            .active_panel_instances
            .get(key)
            .map(|active| active.instance_id)
        else {
            return;
        };
        if let Some(tree) = &panel.tree
            && tree.instance_id == active_instance
        {
            let result = runtime.dispatch_ui_event_with_payload(tree.revision, handler_id, payload);
            match result {
                Ok(tree) if tree.instance_id == active_instance => {
                    panel.tree = Some(tree);
                    panel.error = None;
                }
                Ok(_) => {}
                // An error takes the place of the whole view, which only a failed render does.
                Err(_) if panel.location == SIDEBAR_VIEW => {}
                Err(error) => {
                    panel.error = Some(trf(
                        self.lang.get(),
                        "プラグインの UI イベント処理に失敗しました: {0}",
                        &[&error.to_string()],
                    ));
                }
            }
        }
        self.emit_snapshot();
    }

    /// Runs a composer pill's action. The runtime reports a failure as `ComposerPillFailed`.
    fn press_composer_pill(&mut self, plugin_id: &str, pill_key: &str, path: &[String]) {
        if let Some(runtime) = self
            .entries
            .get(plugin_id)
            .and_then(|entry| entry.runtime.as_ref())
        {
            let _ = runtime.press_composer_pill_item(pill_key, path);
        }
    }

    fn emit_composer(&self, event: PluginComposerEvent) {
        let _ = emit(
            &self.events,
            &self.waker,
            BridgeEvent::PluginComposer(event),
        );
    }

    /// Shows the popover that the sidebar item mounted as `owner` opened, or closes the plugin's.
    fn set_sidebar_popover(&mut self, plugin_id: &str, owner: Option<u64>) -> bool {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return false;
        };
        if owner.is_none() && entry.sidebar_popover.is_none() {
            return false;
        }
        entry.sidebar_popover = owner;
        self.render_entry_panels(plugin_id, RenderScope::Navigation);
        true
    }

    /// Returns whether the change is part of the panels' snapshot.
    fn apply_tab_change(
        &mut self,
        plugin_id: &str,
        tab: PluginPanelTab,
        change: PluginTabChange,
    ) -> bool {
        if let PluginTabChange::State(value) = change {
            let key = tab_state_key(&self.server_id, plugin_id, &tab);
            let mut settings = lock(&self.settings);
            let Some(value) = value else {
                settings.forget(&key);
                return false;
            };
            if let Err(error) = settings.save_device_setting(key, value) {
                eprintln!("paseo-desktop: cannot save the state of a plugin's tab: {error}");
            }
            return false;
        }
        let (modified, title) = match change {
            PluginTabChange::Modified(modified) => (Some(modified), None),
            PluginTabChange::Title(title) => (None, Some(title)),
            PluginTabChange::State(_) => return false,
        };
        if let Some((tab_id, _)) = tab.file {
            let event = BridgeEvent::PluginFileTab(FileTabUpdate {
                plugin_id: plugin_id.to_owned(),
                tab_id,
                modified,
                title,
            });
            let _ = emit(&self.events, &self.waker, event);
            return false;
        }
        let target = PluginPanelTarget {
            panel_id: tab.panel_id,
            agent_id: tab.agent_id,
        };
        let key = (target, tab.location);
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return false;
        };
        let (Some(active), Some(panel)) = (
            entry.active_panel_instances.get_mut(&key),
            entry.panels.get_mut(&key),
        ) else {
            return false;
        };
        if active.workspace_id != tab.workspace_id {
            return false;
        }
        if let Some(modified) = modified {
            active.modified = modified;
            panel.modified = modified;
        }
        if let Some(title) = title {
            active.title = Some(title).filter(|title| !title.is_empty());
            let registered = || {
                let panels = entry.runtime.as_ref()?.contributions().workspace_panels;
                let mut panels = panels.into_iter();
                Some(panels.find(|panel| panel.id == key.0.panel_id)?.title)
            };
            if let Some(title) = active.title.clone().or_else(registered) {
                panel.title = title;
            }
        }
        true
    }

    fn forget_terminal_reader(&mut self, plugin_id: &str) {
        if self.terminal_readers.remove(plugin_id) && self.terminal_readers.is_empty() {
            let _ = self.timelines.send(PluginTimelineCommand::ForgetTerminals);
            // The next reader must not start from what may be gone by then.
            self.terminals.clear();
            self.terminal_hosts.clear();
            self.replace_entities((*self.entities).clone());
        }
    }

    fn drain_runtime_events(&mut self) {
        let plugin_ids = self.entries.keys().cloned().collect::<Vec<_>>();
        let mut changed = false;
        for plugin_id in plugin_ids {
            let events = {
                let Some(entry) = self.entries.get(&plugin_id) else {
                    continue;
                };
                entry
                    .runtime
                    .as_ref()
                    .map(PluginUiRuntime::drain_events)
                    .unwrap_or_default()
            };
            if events.is_empty() {
                continue;
            }
            let mut console_changed = false;
            let mut render_contributions = false;
            let mut render_composer = false;
            for event in events {
                match event {
                    PluginUiEvent::ContributionsChanged { .. } => {
                        render_contributions = true;
                        changed = true;
                    }
                    PluginUiEvent::PanelRendered { tree } => {
                        if let Some(entry) = self.entries.get_mut(&plugin_id) {
                            changed |= entry.apply_rendered_tree(tree);
                        }
                    }
                    PluginUiEvent::Diagnostic { .. } => {
                        changed = true;
                    }
                    PluginUiEvent::ComposerPillsChanged => render_composer = true,
                    PluginUiEvent::TerminalsObserved(true) => {
                        // Once: every plugin reads the same list.
                        let first = self.terminal_readers.is_empty();
                        self.terminal_readers.insert(plugin_id.clone());
                        if first {
                            let entities = self.entities.clone();
                            self.observe_terminals(&entities.hosts, true);
                        }
                    }
                    PluginUiEvent::TerminalsObserved(false) => {
                        self.forget_terminal_reader(&plugin_id);
                    }
                    PluginUiEvent::SidebarPopover { instance_id, open } => {
                        let owner = open.then_some(instance_id);
                        changed |= self.set_sidebar_popover(&plugin_id, owner);
                    }
                    PluginUiEvent::TabChanged { tab, change } => {
                        changed |= self.apply_tab_change(&plugin_id, tab, change);
                    }
                    PluginUiEvent::ComposerPillFailed { message } => {
                        self.emit_composer(PluginComposerEvent::Failed(message));
                    }
                    PluginUiEvent::ComposerPopover {
                        surface,
                        workspace_id,
                        agent_id,
                        open,
                    } => {
                        // The same popover can be reopened with other content.
                        if open && let Some(entry) = self.entries.get_mut(&plugin_id) {
                            render_composer |= entry.composer.remove(&surface).is_some();
                        }
                        self.emit_composer(PluginComposerEvent::Popover {
                            plugin_id: plugin_id.clone(),
                            surface,
                            workspace_id,
                            agent_id,
                            open,
                        });
                    }
                    PluginUiEvent::NotificationOpened {
                        notification_id,
                        handled,
                    } => self.notification_opened(plugin_id.clone(), notification_id, handled),
                    PluginUiEvent::OpenScreenRequested { screen_id, params } => {
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginScreen(PluginScreenRoute {
                                plugin_id: plugin_id.clone(),
                                screen_id,
                                sidebar_item: None,
                                params,
                            }),
                        );
                    }
                    PluginUiEvent::OpenSettingsRequested { screen_id } => {
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginSettings {
                                plugin_id: plugin_id.clone(),
                                screen_id,
                            },
                        );
                    }
                    PluginUiEvent::HtmlFramePost { frame, text } => {
                        let plugin_id = plugin_id.clone();
                        let event = BridgeEvent::PluginHtmlFramePost {
                            plugin_id,
                            frame,
                            text,
                        };
                        let _ = emit(&self.events, &self.waker, event);
                    }
                    PluginUiEvent::OpenExternalUrlRequested { url } => {
                        let _ = emit(&self.events, &self.waker, BridgeEvent::OpenPluginUrl(url));
                    }
                    PluginUiEvent::OpenPanelRequested {
                        panel_id,
                        workspace_id,
                        agent_id,
                        location,
                    } => {
                        let Some(runtime) = self
                            .entries
                            .get(&plugin_id)
                            .and_then(|entry| entry.runtime.as_ref())
                        else {
                            continue;
                        };
                        let Some(panel) = runtime
                            .contributions()
                            .workspace_panels
                            .into_iter()
                            .find(|panel| panel.id == panel_id)
                        else {
                            continue;
                        };
                        let Some(resolved) =
                            resolve_panel_location(&panel.locations, location.as_deref())
                        else {
                            eprintln!(
                                "Workspace panel {panel_id} does not support {} location",
                                location.as_deref().unwrap_or("any")
                            );
                            continue;
                        };
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginPanel {
                                plugin_id: plugin_id.clone(),
                                panel_id,
                                workspace_id,
                                agent_id,
                                agent_panel: panel.context == "agent",
                                location: resolved.to_owned(),
                            },
                        );
                    }
                    PluginUiEvent::Console { stream, message } => {
                        if stream == paseo_plugin_ui::ConsoleStream::Stderr {
                            eprintln!("paseo-desktop: plugin {plugin_id}: {message}");
                        }
                        if let Some(entry) = self.entries.get_mut(&plugin_id) {
                            entry.details.append_console(stream, message);
                            console_changed = true;
                        }
                    }
                    PluginUiEvent::OpenAgentRequested {
                        agent_id,
                        server_id,
                        focus_host,
                    } => {
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginAgent {
                                agent_id,
                                server_id: server_id.unwrap_or_else(|| self.server_id.clone()),
                                focus_host,
                            },
                        );
                    }
                    PluginUiEvent::OpenWorkspaceRequested {
                        workspace_id,
                        server_id,
                        focus_host,
                    } => {
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginWorkspace {
                                workspace_id,
                                server_id: server_id.unwrap_or_else(|| self.server_id.clone()),
                                focus_host,
                            },
                        );
                    }
                    PluginUiEvent::OpenTerminalRequested {
                        terminal_id,
                        workspace_id,
                        server_id,
                    } => self.emit_sidebar_view(SidebarViewEvent::OpenTerminal {
                        server_id: server_id.unwrap_or_else(|| self.server_id.clone()),
                        workspace_id,
                        terminal_id,
                    }),
                    PluginUiEvent::OpenProjectRequested {
                        project_id,
                        server_id,
                    } => self.emit_sidebar_view(SidebarViewEvent::OpenProject {
                        server_id: server_id.unwrap_or_else(|| self.server_id.clone()),
                        project_id,
                    }),
                    PluginUiEvent::OpenUnavailable { entity } => {
                        self.emit_sidebar_view(SidebarViewEvent::Unavailable(entity));
                    }
                    PluginUiEvent::SidebarViewFailed {
                        instance_id,
                        message,
                    } => changed |= self.sidebar_view_failed(&plugin_id, instance_id, message),
                    PluginUiEvent::SidebarViewSelected { selection } => {
                        self.emit_sidebar_view(SidebarViewEvent::Selected(selection));
                    }
                    PluginUiEvent::OpenBrowserRequested {
                        url,
                        workspace_id,
                        server_id,
                    } => {
                        let _ = emit(
                            &self.events,
                            &self.waker,
                            BridgeEvent::OpenPluginBrowser {
                                plugin_id: plugin_id.clone(),
                                url,
                                workspace_id,
                                server_id: server_id.unwrap_or_else(|| self.server_id.clone()),
                            },
                        );
                    }
                }
            }
            if console_changed {
                self.pending_details.publish(
                    &plugin_id,
                    &self.entries[&plugin_id].details,
                    &self.events,
                    &self.waker,
                );
            }
            if render_contributions {
                self.render_timeline(&plugin_id, false);
                self.render_entry_panels(&plugin_id, RenderScope::All);
                self.render_row_badges(&plugin_id, true);
                self.render_composer(&plugin_id, true);
                self.render_file_panels(&plugin_id, true);
                changed = true;
            } else if render_composer {
                changed |= self.render_composer(&plugin_id, false);
            }
        }
        if changed {
            self.emit_snapshot();
        }
    }

    fn replace_panel_workspaces(&mut self, panel_workspaces: BTreeMap<String, String>) {
        if self.panel_workspaces == panel_workspaces {
            return;
        }
        let availability_changed = self.workspace_input.as_ref().is_some_and(|input| {
            self.open_panels.iter().any(|(_, target, _)| {
                target.agent_id.as_deref().is_some_and(|id| {
                    (self.panel_workspaces.get(id) == Some(&input.workspace_id))
                        != (panel_workspaces.get(id) == Some(&input.workspace_id))
                })
            })
        });
        self.panel_workspaces = panel_workspaces;
        if availability_changed {
            self.render_all_panels(RenderScope::All);
            self.emit_snapshot();
        }
    }

    fn mark_desired_error(&mut self, message: String) {
        for plugin_id in self.desired_plugin_ids() {
            let entry = self
                .entries
                .entry(plugin_id)
                .or_insert_with(RuntimeEntry::empty);
            entry.pending_start = None;
            entry.error = Some(message.clone());
        }
    }

    fn notification_opened(&self, plugin_id: String, notification_id: String, handled: bool) {
        let event = BridgeEvent::PluginNotificationOpened {
            plugin_id,
            notification_id,
            handled,
        };
        let _ = emit(&self.events, &self.waker, event);
    }

    /// Unmounts a view that broke, so that it starts afresh when it is next rendered.
    fn sidebar_view_failed(&mut self, plugin_id: &str, instance: u64, message: String) -> bool {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return false;
        };
        let mut active = entry.active_panel_instances.iter();
        let Some((key, _)) = active.find(|(_, active)| active.instance_id == instance) else {
            return false;
        };
        let key = key.clone();
        entry.active_panel_instances.remove(&key);
        if let Some(runtime) = &entry.runtime {
            let _ = runtime.unmount_sidebar_item(instance);
        }
        if let Some(panel) = entry.panels.get_mut(&key) {
            panel.tree = None;
            panel.error = Some(message);
        }
        true
    }

    fn emit_sidebar_view(&self, event: SidebarViewEvent) {
        let event = BridgeEvent::PluginSidebarView(event);
        let _ = emit(&self.events, &self.waker, event);
    }

    fn emit_snapshot(&self) {
        let plugins = self
            .entries
            .iter()
            .map(|(plugin_id, entry)| {
                let (diagnostics, contributions) = entry
                    .runtime
                    .as_ref()
                    .map(|runtime| (runtime.diagnostics(), runtime.contributions()))
                    .unwrap_or_default();
                PluginRuntimeSnapshot {
                    plugin_id: plugin_id.clone(),
                    error: entry.error.clone().or_else(|| {
                        self.pending_shutdowns.get(plugin_id)?.issue.map(|issue| {
                            let lang = self.lang.get();
                            previous_cleanup_issue(lang, tr(lang, issue))
                        })
                    }),
                    last_shutdown_cleanup_invoked: entry.last_shutdown_cleanup_invoked,
                    timeline_transformers: contributions.timeline_transformers,
                    timeline_renderers: contributions.timeline_renderers,
                    themes: (entry.known && entry.pending_start.is_none())
                        .then_some(contributions.themes),
                    timeline: entry.timeline.clone(),
                    // Keep settings tabs and sidebar items in registration order.
                    panels: entry
                        .panels
                        .values()
                        .filter(|p| {
                            !matches!(p.location.as_str(), "settings" | "screen")
                                && !is_sidebar(&p.location)
                        })
                        .chain(contributions.screens.iter().filter_map(|screen| {
                            entry
                                .panels
                                .get(&(screen.id.as_str().into(), "screen".into()))
                        }))
                        .chain(
                            contributions
                                .sidebar_header_items
                                .iter()
                                .filter_map(|item| {
                                    entry
                                        .panels
                                        .get(&(item.id.as_str().into(), "sidebar".into()))
                                }),
                        )
                        .chain(
                            contributions
                                .sidebar_footer_items
                                .iter()
                                .filter_map(|item| {
                                    let location = if item.icon {
                                        "sidebarFooterIcon"
                                    } else {
                                        "sidebarFooter"
                                    };
                                    entry
                                        .panels
                                        .get(&(item.id.as_str().into(), location.into()))
                                }),
                        )
                        .chain(contributions.sidebar_views.iter().filter_map(|view| {
                            let id = plugin_sidebar_view::panel_id(&view.id);
                            entry.panels.get(&(id.as_str().into(), SIDEBAR_VIEW.into()))
                        }))
                        .chain({
                            let panels = entry.panels.values();
                            panels.filter(|panel| panel.location == SIDEBAR_POPOVER)
                        })
                        .chain(contributions.settings_screens.iter().filter_map(|screen| {
                            entry
                                .panels
                                .get(&(screen.id.as_str().into(), "settings".into()))
                        }))
                        .cloned()
                        .collect(),
                    sidebar_items: contributions.legacy_sidebar_items,
                    row_badges: contributions
                        .workspace_row_badge_items
                        .into_iter()
                        .map(|item| crate::state::PluginRowBadgeSnapshot {
                            trees: entry
                                .row_badges
                                .iter()
                                .filter(|((id, _), _)| *id == item.id)
                                .filter_map(|((_, workspace), tree)| {
                                    let tree = tree.as_ref()?;
                                    (tree.root != NeutralNode::Empty)
                                        .then(|| (workspace.clone(), tree.clone()))
                                })
                                .collect(),
                            item,
                        })
                        .collect(),
                    diagnostics,
                    command_center_items: contributions.command_center_items,
                    shortcuts: PluginShortcuts {
                        actions: contributions.actions,
                        keybindings: contributions.keybindings,
                    },
                    attachment_sources: contributions.attachment_sources,
                    composer_pills: contributions.composer_pills,
                    composer: ComposerSnapshot {
                        items: contributions.composer_pill_items,
                        toolbar_items: contributions.composer_items,
                        new_workspace_items: contributions.new_workspace_items,
                        chat_footer_items: contributions.chat_footer_items,
                        slash_commands: contributions.slash_commands,
                        reads_composers: contributions.reads_composers,
                        surfaces: entry.composer.clone(),
                    },
                    file_panels: FilePanelsSnapshot {
                        panels: contributions.file_panels,
                        trees: entry
                            .file_panels
                            .iter()
                            .map(|(key, panel)| (key.clone(), panel.tree.clone()))
                            .collect(),
                    },
                }
            })
            .collect();
        let _ = emit(
            &self.events,
            &self.waker,
            BridgeEvent::PluginPanelsUpdated { plugins },
        );
    }

    fn shutdown_all_runtimes(&mut self) {
        let deadline = Instant::now() + RUNTIME_SHUTDOWN_TIMEOUT;
        for plugin_id in self.entries.keys().cloned().collect::<Vec<_>>() {
            self.stop_runtime(&plugin_id);
        }
        // Share one bounded wait across all workers when the supervisor itself exits.
        for shutdown in self.pending_shutdowns.values_mut() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if shutdown.done.recv_timeout(remaining).is_ok()
                && let Some(helper) = shutdown.helper.take()
            {
                let _ = helper.join();
            }
        }
    }
}

/// Where a plugin draws in the sidebar: rows above the workspace list, a view in its place, rows
/// above the footer's icon line, and icons on that line.
pub(crate) fn is_sidebar(location: &str) -> bool {
    matches!(
        location,
        "sidebar" | "sidebarFooter" | "sidebarFooterIcon" | SIDEBAR_POPOVER | SIDEBAR_VIEW
    )
}

/// Where the plugin's view in place of the workspace list is mounted.
pub(crate) const SIDEBAR_VIEW: &str = "sidebarView";

/// Where the open popover of a plugin's sidebar item is mounted.
pub(crate) const SIDEBAR_POPOVER: &str = "sidebarPopover";

/// The panel id of a sidebar item's popover, as the runtime names it.
pub(crate) fn popover_id(location: &str, item_id: &str) -> String {
    format!("popover:{location}:{item_id}")
}

fn surface(id: &str, title: String, location: &str) -> paseo_plugin_ui::WorkspacePanelContribution {
    paseo_plugin_ui::WorkspacePanelContribution {
        id: id.into(),
        title,
        icon: None,
        locations: vec![location.into()],
        context: location.into(),
        min_width: None,
    }
}

pub(crate) fn panel_tab(
    target: &PluginPanelTarget,
    location: &str,
    workspace_id: &str,
) -> PluginPanelTab {
    PluginPanelTab {
        panel_id: target.panel_id.clone(),
        location: location.to_owned(),
        workspace_id: workspace_id.to_owned(),
        agent_id: target.agent_id.clone(),
        file: None,
    }
}

fn file_panel_tab(mount: &FilePanelMount) -> PluginPanelTab {
    PluginPanelTab {
        file: Some((mount.input.tab_id.clone(), mount.input.path.clone())),
        ..panel_tab(&mount.panel_id.as_str().into(), "file", &mount.workspace_id)
    }
}

fn node_has_handler(node: &NeutralNode, handler_id: u64) -> bool {
    match node {
        NeutralNode::Empty | NeutralNode::Text { .. } => false,
        NeutralNode::Element {
            events, children, ..
        } => {
            events.values().any(|id| *id == handler_id)
                || children
                    .iter()
                    .any(|child| node_has_handler(child, handler_id))
        }
    }
}

fn previous_cleanup_issue(lang: Lang, error: &str) -> String {
    trf(
        lang,
        "前回のプラグインクライアントのクリーンアップ時の問題: {0}",
        &[error],
    )
}

struct RuntimeShutdownOutcome {
    cleanup_invoked: bool,
    error: Option<String>,
}

struct PendingShutdown {
    done: Receiver<RuntimeShutdownOutcome>,
    helper: Option<JoinHandle<()>>,
    started_at: Instant,
    issue: Option<&'static str>,
}

impl PendingShutdown {
    fn spawn(runtime: PluginUiRuntime) -> Self {
        let started_at = Instant::now();
        let (done, receiver) = channel();
        let helper = thread::Builder::new()
            .name("paseo-plugin-ui-shutdown".to_owned())
            .spawn(move || {
                let report = runtime.shutdown();
                // An error can return before shutdown joins the worker. Drop joins it
                // even in that case, so only a message sent after drop confirms exit.
                drop(runtime);
                let outcome = match report {
                    Ok(report) => RuntimeShutdownOutcome {
                        cleanup_invoked: report.cleanup_invoked,
                        error: report.cleanup_error.map(|error| error.to_string()),
                    },
                    Err(error) => RuntimeShutdownOutcome {
                        cleanup_invoked: false,
                        error: Some(error.to_string()),
                    },
                };
                let _ = done.send(outcome);
            });
        Self {
            done: receiver,
            issue: helper
                .is_err()
                .then_some("プラグインランタイムの終了処理用スレッドを起動できませんでした"),
            helper: helper.ok(),
            started_at,
        }
    }

    fn poll(&mut self) -> Option<RuntimeShutdownOutcome> {
        if !self.helper.as_ref()?.is_finished() {
            if self.started_at.elapsed() >= RUNTIME_SHUTDOWN_TIMEOUT {
                self.issue = Some("プラグインランタイムの終了処理がタイムアウトしました");
            }
            return None;
        }
        let _ = self.helper.take()?.join();
        match self.done.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(_) => {
                // A disconnected sender alone is not confirmation. Keep the id blocked.
                self.issue = Some("プラグインランタイムの終了を確認できないまま処理が完了しました");
                None
            }
        }
    }
}

struct DesktopPluginHost {
    server_id: String,
    workspace_ids: Arc<Mutex<BTreeSet<String>>>,
    settings: Arc<Mutex<PreferenceStore>>,
    plugin_id: String,
    control_commands: tokio_mpsc::Sender<ControlCommand>,
    cancellations: Arc<Mutex<BTreeMap<u64, Arc<AtomicBool>>>>,
    subscriptions: Mutex<BTreeMap<u64, tokio::sync::oneshot::Sender<()>>>,
    timelines: tokio_mpsc::UnboundedSender<PluginTimelineCommand>,
    /// The UI, which owns the composers.
    ui: Option<(Sender<BridgeEvent>, BridgeWaker)>,
    lang: Lang,
    /// The directory the plugin starts with.
    entities: Arc<PluginEntities>,
}

impl DesktopPluginHost {
    fn new(
        server_id: String,
        workspace_ids: Arc<Mutex<BTreeSet<String>>>,
        settings: Arc<Mutex<PreferenceStore>>,
        plugin_id: String,
        control_commands: tokio_mpsc::Sender<ControlCommand>,
    ) -> Self {
        Self {
            server_id,
            workspace_ids,
            settings,
            plugin_id,
            control_commands,
            cancellations: Arc::new(Mutex::new(BTreeMap::new())),
            subscriptions: Mutex::default(),
            timelines: tokio_mpsc::unbounded_channel().0,
            ui: None,
            lang: Lang::En,
            entities: Arc::default(),
        }
    }

    /// Sends a command to the displayed host or to one the plugin connected to.
    fn send_to(&self, connection: Option<u64>, command: PluginTimelineCommand) {
        let command = match connection {
            Some(connection) => PluginTimelineCommand::Host(connection, Box::new(command)),
            None => command,
        };
        if let Err(tokio_mpsc::error::SendError(command)) = self.timelines.send(command) {
            command.refuse("the daemon is unavailable");
        }
    }

    fn settings_key(&self, id: &str) -> String {
        serde_json::json!([self.plugin_id, id]).to_string()
    }
}

impl PluginClientHost for DesktopPluginHost {
    fn locale(&self) -> String {
        crate::state::registry_locale(self.lang).into()
    }

    fn validate_browser_request(
        &self,
        url: &str,
        workspace_id: &str,
        server_id: Option<&str>,
    ) -> Result<(), String> {
        if crate::browser::validated_url(url).is_none() {
            return Err("Only absolute HTTP(S) URLs are supported.".into());
        }
        if server_id.is_some_and(|id| id != self.server_id)
            || !lock(&self.workspace_ids).contains(workspace_id)
        {
            return Err("Workspace is unavailable on the requested host.".into());
        }
        Ok(())
    }

    fn read_device_settings(&self, id: &str) -> Result<Option<Value>, String> {
        let mut settings = lock(&self.settings);
        settings.sync();
        Ok(settings.get(&self.settings_key(id)).cloned())
    }

    fn write_device_settings(&self, id: &str, value: Value) -> Result<(), String> {
        lock(&self.settings).save_device_setting(self.settings_key(id), value)
    }

    fn show_toast(&self, toast: paseo_plugin_ui::PluginToast) {
        if let Some((events, waker)) = &self.ui {
            let plugin_id = self.plugin_id.clone();
            emit(events, waker, BridgeEvent::PluginToast { plugin_id, toast });
        }
    }

    fn copy_text(&self, text: &str) -> Result<(), String> {
        rune::clipboard::clipboard_write_formats(rune::ClipboardOffer::new().text(text.to_owned()))
            .map_err(|error| error.to_string())
    }

    fn invoke_rpc(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<Value, HostCallError>>,
    ) {
        self.invoke_rpc_output(
            invocation,
            HostCompletion::new(move |result: Result<RpcOutput, HostCallError>| {
                completion
                    .clone()
                    .complete(result.and_then(|output| match output {
                        RpcOutput::Json(value) => Ok(value.unwrap_or(Value::Null)),
                        _ => Err(HostCallError::new("expected JSON RPC output")),
                    }));
            }),
        );
    }

    fn invoke_rpc_output(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let operation_id = invocation.operation_id;
        let cancelled = Arc::new(AtomicBool::new(false));
        lock(&self.cancellations).insert(operation_id, cancelled.clone());
        let request = PluginRpcControlRequest {
            plugin_id: self.plugin_id.clone(),
            operation_id,
            method: invocation.method,
            input: invocation.input,
            completion,
            cancelled,
            cancellations: self.cancellations.clone(),
        };
        match self
            .control_commands
            .try_send(ControlCommand::InvokePluginRpc(request))
        {
            Ok(()) => {}
            Err(tokio_mpsc::error::TrySendError::Full(ControlCommand::InvokePluginRpc(
                request,
            )))
            | Err(tokio_mpsc::error::TrySendError::Closed(ControlCommand::InvokePluginRpc(
                request,
            ))) => {
                lock(&self.cancellations).remove(&operation_id);
                request.completion.complete(Err(HostCallError::new(
                    "the daemon command queue is unavailable",
                )));
            }
            Err(_) => {}
        }
    }

    fn subscribe_rpc(&self, invocation: RpcInvocation, events: RpcEventSink) {
        let (sender, cancel) = tokio::sync::oneshot::channel();
        let mut subscriptions = lock(&self.subscriptions);
        subscriptions.retain(|_, sender| !sender.is_closed());
        let id = invocation.operation_id;
        if self
            .control_commands
            .try_send(ControlCommand::SubscribePluginRpc {
                plugin_id: self.plugin_id.clone(),
                invocation,
                events: events.clone(),
                cancel,
            })
            .is_ok()
        {
            subscriptions.insert(id, sender);
        } else {
            events.send(RpcSubscriptionEvent::Closed(Some(
                "the daemon command queue is unavailable".into(),
            )));
        }
    }

    fn fetch_agent_timeline(
        &self,
        _: u64,
        connection: Option<u64>,
        agent_id: &str,
        options: Value,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let request = PluginTimelineCommand::Fetch {
            agent_id: agent_id.to_owned(),
            options,
            completion,
        };
        self.send_to(connection, request);
    }

    fn subscribe_agent_timeline(
        &self,
        operation_id: u64,
        connection: Option<u64>,
        agent_id: &str,
        events: RpcEventSink,
    ) {
        let request = PluginTimelineCommand::Subscribe {
            operation_id,
            agent_id: agent_id.to_owned(),
            events,
        };
        self.send_to(connection, request);
    }

    fn file_request(
        &self,
        request: PluginFileRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let command = PluginFileCommand::Request {
            request,
            completion,
        };
        self.send_to(None, PluginTimelineCommand::File(command));
    }

    fn composer_request(
        &self,
        request: PluginComposerRequest,
        completion: HostCompletion<Result<(), HostCallError>>,
    ) {
        let call = BridgeEvent::PluginComposerCall(Box::new(PluginComposerCall {
            plugin_id: self.plugin_id.clone(),
            request,
            reply: completion.clone(),
        }));
        let ui = self.ui.as_ref();
        if !ui.is_some_and(|(events, waker)| emit(events, waker, call)) {
            completion.complete(Err(HostCallError::new("Composers are unavailable")));
        }
    }

    fn watch_file(&self, operation_id: u64, target: PluginFileTarget, events: RpcEventSink) {
        let command = PluginFileCommand::Watch {
            operation_id,
            target,
            events,
        };
        self.send_to(None, PluginTimelineCommand::File(command));
    }

    fn cancel_rpc(&self, operation_id: u64) {
        let _ = self
            .timelines
            .send(PluginTimelineCommand::Cancel { operation_id });
        if let Some(sender) = lock(&self.subscriptions).remove(&operation_id) {
            let _ = sender.send(());
        }
        if let Some(cancelled) = lock(&self.cancellations).get(&operation_id) {
            cancelled.store(true, Ordering::SeqCst);
        }
    }

    fn server_id(&self) -> Option<String> {
        Some(self.server_id.clone())
    }

    fn entities(&self) -> Arc<PluginEntities> {
        self.entities.clone()
    }

    fn session_connect(&self, operation_id: u64, server_id: &str, events: RpcEventSink) {
        let command = PluginTimelineCommand::Connect {
            operation_id,
            server_id: server_id.to_owned(),
            events,
        };
        self.send_to(None, command);
    }

    fn session_info(
        &self,
        connection: Option<u64>,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let command = PluginSessionCommand::Info { completion };
        self.send_to(connection, PluginTimelineCommand::Session(command));
    }

    fn session_request(
        &self,
        operation_id: u64,
        request: PluginSessionRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let connection = request.connection;
        let command = PluginSessionCommand::Request {
            operation_id,
            request,
            completion,
        };
        self.send_to(connection, PluginTimelineCommand::Session(command));
    }

    fn session_send(
        &self,
        request: PluginSessionRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        let command = PluginSessionCommand::Send {
            message: request.message,
            completion,
        };
        self.send_to(request.connection, PluginTimelineCommand::Session(command));
    }

    fn session_subscribe(
        &self,
        operation_id: u64,
        request: PluginSessionRequest,
        events: RpcEventSink,
    ) {
        let connection = request.connection;
        let command = PluginSessionCommand::Subscribe {
            operation_id,
            request,
            events,
        };
        self.send_to(connection, PluginTimelineCommand::Session(command));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_are_read_of_every_host_that_is_online() {
        let (events, _received) = channel();
        let control = tokio_mpsc::channel(1).0;
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        let (timelines, mut asked) = tokio_mpsc::unbounded_channel();
        let (commands, _own) = channel();
        state.timelines = timelines;
        state.own_commands = Some(commands);
        state.server_id = "own".into();
        state.terminal_readers.insert(ID.into());
        let mut directory = |state: &mut SupervisorState, far| {
            let host = |id: &str, status| PluginHostSummary {
                server_id: id.into(),
                label: id.into(),
                status,
            };
            let entities = PluginEntities {
                hosts: vec![
                    host("own", "online"),
                    host("far", far),
                    host("off", "error"),
                ],
                ..PluginEntities::default()
            };
            state.process_command(PluginPanelCommand::DirectoryChanged {
                panel_workspaces: BTreeMap::new(),
                workspace_ids: BTreeSet::new(),
                entities: Some(Arc::new(entities)),
            });
            match asked.try_recv() {
                Ok(PluginTimelineCommand::ObserveTerminals { others, .. }) => others,
                _ => panic!("no terminals were asked for"),
            }
        };
        assert_eq!(directory(&mut state, "online"), ["far".to_owned()].into());
        for (host, terminals) in [
            ("own", Ok(vec!["1".to_owned()])),
            ("far", Ok(vec!["2".to_owned()])),
            ("off", Ok(vec!["3".to_owned()])),
        ] {
            state.process_command(PluginPanelCommand::TerminalsChanged(host.into(), terminals));
        }
        assert_eq!(state.entities.terminals, ["2", "1"]);
        let refused = Err("Update the host".to_owned());
        state.process_command(PluginPanelCommand::TerminalsChanged("far".into(), refused));
        assert_eq!(state.entities.terminals, ["1"]);
        assert_eq!(state.entities.terminal_errors["far"], "Update the host");
        assert!(directory(&mut state, "offline").is_empty());
        assert!(state.entities.terminal_errors.is_empty());
    }

    #[test]
    fn connected_without_plugins_skips_compact_layout() {
        let mut desktop = crate::state::State::default();
        let (commands, inputs) = channel();
        desktop.bridge_commands = Some(commands);
        assert!(desktop.is_connected());
        desktop.sync_plugin_layout(599.0);
        assert!(inputs.try_recv().is_err());
    }

    #[test]
    fn app_requirement_errors_stay_recognizable_in_both_languages() {
        let requirements = PluginRequirements {
            app: Some(">=99.0.0".into()),
            paseo: None,
        };
        for lang in [Lang::En, Lang::Ja] {
            let message = check_app_requirements(lang, ID, Some(&requirements)).unwrap_err();
            assert!(is_app_requirement_error(&message));
            assert!(message.contains(match lang {
                Lang::En => "requires Paseo app >=99.0.0",
                Lang::Ja => "には Paseo アプリ >=99.0.0 が必要です",
            }));
        }
    }

    #[test]
    fn legacy_plugins_without_requirements_are_accepted() {
        let empty = PluginRequirements {
            app: None,
            paseo: None,
        };
        for lang in [Lang::En, Lang::Ja] {
            assert!(check_app_requirements(lang, ID, None).is_ok());
            assert!(check_app_requirements(lang, ID, Some(&empty)).is_ok());
        }
    }

    #[test]
    fn console_batches_queue_one_notification_until_drained() {
        let (events, updates) = channel();
        let waker: BridgeWaker = Arc::new(|| {});
        let pending = PendingRuntimeDetails::default();
        let mut details = PluginRuntimeDetails::default();
        for n in 0..250 {
            details.append_console(paseo_plugin_ui::ConsoleStream::Stdout, n.to_string());
            pending.publish("plugin", &details, &events, &waker);
        }
        let BridgeEvent::PluginGallery(PluginGalleryUpdate::RuntimeDetails(id, slot)) =
            updates.try_recv().unwrap()
        else {
            panic!("expected runtime details");
        };
        assert!(updates.try_recv().is_err());
        assert_eq!(slot.take(&id).unwrap(), details);
        pending.publish("plugin", &details, &events, &waker);
        assert!(updates.try_recv().is_ok());
    }

    #[test]
    fn device_preferences_survive_reopen_and_are_scoped_to_plugin_and_definition() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("desktop/plugin-settings.json");
        let (commands, _receiver) = tokio_mpsc::channel(1);
        let open = |plugin: &str| {
            DesktopPluginHost::new(
                String::new(),
                Arc::default(),
                Arc::new(Mutex::new(PreferenceStore::load(path.clone()))),
                plugin.into(),
                commands.clone(),
            )
        };
        let value = serde_json::json!({"version":1,"values":{"enabled":true}});
        open("plugin")
            .write_device_settings("display", value.clone())
            .unwrap();
        assert_eq!(
            open("plugin").read_device_settings("display").unwrap(),
            Some(value)
        );
        for (plugin, id) in [("other", "display"), ("plugin", "other")] {
            assert_eq!(open(plugin).read_device_settings(id).unwrap(), None);
        }
    }

    const ID: &str = "slow-plugin";

    fn plugin() -> PluginInstallation {
        PluginInstallation {
            id: ID.into(),
            registry_id: None,
            title: ID.into(),
            version: "1".into(),
            source: "local".into(),
            enabled: true,
            required: false,
            status: PluginStatus::Running,
            directory: String::new(),
            error: None,
            description: None,
            icon: None,
            media: Vec::new(),
        }
    }

    fn catalog_entry(hash: &str) -> PluginCatalogEntry {
        let source = r#"export default function contribute(client) {
            void client.paseo.agents.list({ subscribe: true });
            client.addCommandCenterItem({ context: "workspace", id: "item", title: "HASH", onSelect() {} });
            return function cleanup() { throw new Error("cleanup marker"); };
        }"#
        .replace("HASH", hash);
        catalog_entry_of(hash, &source)
    }

    fn catalog_entry_of(hash: &str, source: &str) -> PluginCatalogEntry {
        let bundle = serde_json::json!({
            "format": "paseo-rs.module-graph.v1",
            "graph": {
                "entry": "client.js",
                "modules": { "client.js": { "source": source, "resolved_imports": {}, "hash": hash } }
            }
        });
        PluginCatalogEntry {
            id: paseo_protocol::PluginId::new(ID.to_owned()).unwrap(),
            client_bundle: Some(bundle.to_string()),
            client_bundle_hash: Some(crate::plugin_bundle_cache::digest(&bundle.to_string())),
            requirements: Some(PluginRequirements {
                app: Some(">=0.21.0".into()),
                paseo: None,
            }),
        }
    }

    fn reload() -> PluginPanelCommand {
        PluginPanelCommand::PluginActionFinished {
            plugin_id: ID.into(),
            action: PluginActionKind::Reload,
            outcome: PluginActionOutcome::Succeeded,
        }
    }

    #[test]
    fn client_requires_approval_and_revocation_stops_an_active_runtime() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![catalog_entry("unreviewed")]);
        assert!(state.entries.is_empty());

        state.process_command(PluginPanelCommand::SetPluginApprovals {
            allowed: BTreeSet::from([ID.into()]),
            bypass: false,
        });
        state.catalog_loaded(vec![catalog_entry("allowed")]);
        assert!(state.entries[ID].runtime.is_some());

        state.process_command(PluginPanelCommand::SetPluginApprovals {
            allowed: BTreeSet::new(),
            bypass: false,
        });
        assert!(state.pending_shutdowns.contains_key(ID));
        state.catalog_loaded(vec![catalog_entry("denied")]);
        assert!(state.entries.is_empty());
        assert!(
            matches!(updates.try_iter().last(), Some(BridgeEvent::PluginPanelsUpdated { plugins }) if plugins.is_empty())
        );
        state.shutdown_all_runtimes();
    }

    #[test]
    fn a_new_language_relabels_the_running_plugins_without_a_restart() {
        let (control, mut requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let source = r#"import { defineTranslations } from "@getpaseo/plugin/client";
            const messages = defineTranslations({ resources: {
                en: { title: "Notes" }, ja: { title: "メモ" },
            } });
            export default client => {
                client.addWorkspacePanel({ id: "one", title: messages.message("title"),
                    Component: () => null });
                return () => {};
            }"#;
        state.catalog_loaded(vec![catalog_entry_of("one", source)]);
        state.follow_language();
        while requests.try_recv().is_ok() {}
        let title = |updates: &Receiver<BridgeEvent>| {
            updates.try_iter().fold(None, |shown, event| match event {
                BridgeEvent::PluginPanelsUpdated { plugins } => Some(plugins),
                _ => shown,
            })
        };
        assert_eq!(title(&updates).unwrap()[0].panels[0].title, "メモ");
        state.lang.set(Lang::En);
        state.follow_language();
        assert_eq!(title(&updates).unwrap()[0].panels[0].title, "Notes");
        assert!(requests.try_recv().is_err());
        assert!(!state.pending_shutdowns.contains_key(ID));
        state.shutdown_all_runtimes();
    }

    #[test]
    fn mismatched_bundle_is_neither_started_nor_cached() {
        let temp = tempfile::tempdir().unwrap();
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.catalog_cache = BundleCache::load(temp.path(), "server");
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut entry = catalog_entry("received");
        entry.client_bundle_hash = catalog_entry("expected").client_bundle_hash;
        state.catalog_loaded(vec![entry]);
        let entry = &state.entries[ID];
        assert!(entry.runtime.is_none());
        assert!(entry.pending_start.is_none());
        assert!(
            entry
                .error
                .as_deref()
                .unwrap()
                .contains("SHA-256 が一致しません")
        );
        assert!(state.catalog_cache.is_empty());
        assert!(BundleCache::load(temp.path(), "server").is_empty());
    }

    #[test]
    fn gallery_classifies_clients_from_resolved_bundles_before_approval() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.replace_plugins(vec![plugin()]);
        for raw in ["", "nonempty"] {
            let mut entry = catalog_entry("test");
            entry.client_bundle = Some(raw.into());
            entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(raw));
            for _ in 0..2 {
                state.catalog_loaded(vec![entry.clone()]);
                assert!(updates.try_iter().any(|event| matches!(
                    event, BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(ids))
                        if ids.contains(ID) != raw.is_empty()
                )));
                entry.client_bundle = None;
            }
        }
    }

    #[test]
    fn composer_surfaces_follow_the_visible_agent() {
        let source = r#"
            import {createElement} from "react";
            import {ComposerPill} from "@getpaseo/plugin/client/ui";
            export default client => {
                let pill;
                const add = () => { pill = client.addComposerPill({
                    id: "late", workspaceId: "w", agentId: "a",
                    button: { title: "Late", icon: ({agentId}) => agentId, label: "0",
                        behavior: { kind: "popover", Content: ({close}) => "details" } },
                }); };
                client.addCommandCenterItem({ context: "workspace", id: "add", title: "Add", onSelect: add});
                client.addCommandCenterItem({ context: "workspace", id: "tick", title: "Tick", onSelect() { pill.update({label: "1"}); }});
                client.addCommandCenterItem({ context: "workspace", id: "done", title: "Done", onSelect() { pill.update({icon: () => "done"}); }});
                client.addWorkspacePanel({id: "panel", title: "Panel", locations: ["workspace"], Component: () => null});
                client.addChatFooterItem({id: "end", Component: ({agentId}) => agentId});
                return () => {};
            };
        "#;
        let bundle = serde_json::json!({
            "format": "paseo-rs.module-graph.v1",
            "graph": {
                "entry": "client.js",
                "modules": { "client.js": { "source": source, "resolved_imports": {}, "hash": "a" } }
            }
        })
        .to_string();
        let mut entry = catalog_entry("a");
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle));
        entry.client_bundle = Some(bundle);
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![entry]);
        state.drain_runtime_events();
        let latest = || {
            updates
                .try_iter()
                .filter_map(|event| match event {
                    BridgeEvent::PluginPanelsUpdated { mut plugins } => Some(plugins.remove(0)),
                    _ => None,
                })
                .last()
        };
        latest();
        let select = |state: &mut SupervisorState, item: &str| {
            state.process_command(PluginPanelCommand::RunCommand {
                plugin_id: ID.into(),
                command: PluginCommandRef::Item(item.into()),
                target: Default::default(),
            });
            state.drain_runtime_events();
        };
        // The UI has to learn of the first pill before it can say which composer is visible.
        select(&mut state, "add");
        let snapshot = latest().expect("the first pill is published");
        assert!(snapshot.composer.surfaces.is_empty());
        let key = snapshot.composer_pills[0].key.clone();
        select(&mut state, "tick");
        assert!(latest().is_none(), "a pill out of sight redraws nothing");

        let icon = ComposerSurface::Icon { key: key.clone() };
        let popover = ComposerSurface::PillPopover { key, path: vec![] };
        let mount = |agent: &str, open: bool| {
            PluginPanelCommand::ComposerChanged(ComposerMount {
                workspace_id: "w".into(),
                agent_id: Some(agent.into()),
                chats: vec![agent.into()],
                popover: open.then(|| (ID.to_owned(), popover.clone())),
                ..ComposerMount::default()
            })
        };
        state.process_command(mount("a", true));
        let surfaces = latest().unwrap().composer.surfaces;
        assert_eq!(surfaces.len(), 3, "the icon, the popover and the footer");
        let text_of = |tree: &Result<Arc<NeutralUiTree>, String>| match &tree.as_ref().unwrap().root
        {
            NeutralNode::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text_of(&surfaces[&icon]), "a");
        assert_eq!(text_of(&surfaces[&popover]), "details");
        select(&mut state, "tick");
        state.process_command(mount("a", false));
        let snapshot = latest().unwrap();
        assert_eq!(snapshot.composer_pills[0].label.as_deref(), Some("1"));
        assert_eq!(snapshot.composer.surfaces.len(), 2);
        let first = snapshot.composer.surfaces[&icon].clone().unwrap();
        select(&mut state, "tick");
        assert!(latest().is_none(), "the same icon stays mounted");
        select(&mut state, "done");
        let surfaces = latest().unwrap().composer.surfaces;
        assert_eq!(text_of(&surfaces[&icon]), "done");
        assert_ne!(
            surfaces[&icon].as_ref().unwrap().instance_id,
            first.instance_id
        );
        state.process_command(mount("b", false));
        let surfaces = latest().unwrap().composer.surfaces;
        assert!(!surfaces.contains_key(&icon) && surfaces.len() == 1);

        // Every chat on screen has its own footer, which stays when the focus moves.
        let mut footers = |focused: &str, chats: &[&str]| {
            state.process_command(PluginPanelCommand::ComposerChanged(ComposerMount {
                workspace_id: "w".into(),
                agent_id: Some(focused.into()),
                chats: chats.iter().map(|chat| (*chat).to_owned()).collect(),
                ..ComposerMount::default()
            }));
            let surfaces = latest().unwrap().composer.surfaces;
            let drawn = surfaces.iter().filter_map(|(surface, tree)| match surface {
                ComposerSurface::ChatFooter { .. } => {
                    Some((text_of(tree), tree.as_ref().unwrap().instance_id))
                }
                _ => None,
            });
            drawn.collect::<Vec<_>>()
        };
        let both = footers("b", &["b", "c"]);
        assert_eq!([&*both[0].0, &*both[1].0], ["b", "c"]);
        assert_eq!(footers("c", &["b", "c"]), both);
        assert_eq!(footers("c", &["c"]), both[1..]);
        state.shutdown_all_runtimes();
    }

    #[test]
    fn an_opened_notification_reaches_the_plugin_and_its_answer_comes_back() {
        let source = r#"
            export default client => client.onNotificationOpen(async ({event, navigation}) => {
                if (!event.data) throw new Error("nothing to open");
                navigation.openAgent({agentId: event.data.agent});
            });
        "#;
        let bundle = serde_json::json!({
            "format": "paseo-rs.module-graph.v1",
            "graph": {
                "entry": "client.js",
                "modules": { "client.js": { "source": source, "resolved_imports": {}, "hash": "a" } }
            }
        })
        .to_string();
        let mut entry = catalog_entry("a");
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle));
        entry.client_bundle = Some(bundle);
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![entry]);
        state.drain_runtime_events();
        let mut answer = |plugin_id: &str, data: Option<Value>| {
            state.process_command(PluginPanelCommand::OpenNotification {
                plugin_id: plugin_id.into(),
                opened: paseo_plugin_ui::PluginNotificationOpened {
                    notification_id: "n".into(),
                    data,
                },
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut agent = None;
            loop {
                state.drain_runtime_events();
                for event in updates.try_iter() {
                    match event {
                        BridgeEvent::OpenPluginAgent { agent_id, .. } => agent = Some(agent_id),
                        BridgeEvent::PluginNotificationOpened { handled, .. } => {
                            return (handled, agent);
                        }
                        _ => {}
                    }
                }
                assert!(std::time::Instant::now() < deadline, "no answer");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let data = serde_json::json!({"agent": "a"});
        assert_eq!(answer(ID, Some(data)), (true, Some("a".to_owned())));
        assert_eq!(answer(ID, None), (false, None));
        assert_eq!(answer("nobody", None), (false, None));
        state.shutdown_all_runtimes();
    }

    #[test]
    fn toolbar_items_hear_the_composer_they_sit_in_and_command_it() {
        let source = r#"
            import {createElement} from "react";
            import {useComposer} from "@getpaseo/plugin/client";
            import {Action} from "@getpaseo/plugin/client/ui";
            export default client => client.addComposerItem({
                id: "shout",
                Component() {
                    const composer = useComposer();
                    return createElement(Action, {title: composer.prompt, icon: "Gauge",
                        onPress: () => composer.setPrompt(composer.prompt.toUpperCase())});
                },
            });
        "#;
        let bundle = serde_json::json!({
            "format": "paseo-rs.module-graph.v1",
            "graph": {
                "entry": "client.js",
                "modules": { "client.js": { "source": source, "resolved_imports": {}, "hash": "a" } }
            }
        })
        .to_string();
        let mut entry = catalog_entry("a");
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle));
        entry.client_bundle = Some(bundle);
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![entry]);
        state.drain_runtime_events();
        let latest = |updates: &Receiver<BridgeEvent>| {
            let plugins = updates.try_iter().filter_map(|event| match event {
                BridgeEvent::PluginPanelsUpdated { mut plugins } => Some(plugins.remove(0)),
                _ => None,
            });
            plugins.last().map(|plugin| plugin.composer)
        };
        let composer = latest(&updates).unwrap();
        assert_eq!(composer.toolbar_items, ["shout"]);
        assert!(composer.surfaces.is_empty());

        let mut ui = crate::State::default();
        let key = crate::plugin_composers::shown(&ui).unwrap();
        let id = crate::plugin_composers::composer_id(&key);
        let mut show = |state: &mut SupervisorState, prompt: &str| {
            ui.set_composer_text(&key, prompt.into());
            state.process_command(PluginPanelCommand::ComposerChanged(ComposerMount {
                toolbar: Some(id.clone()),
                states: Arc::new(crate::plugin_composers::states(&ui, false)),
                ..ComposerMount::default()
            }));
            state.drain_runtime_events();
        };
        let surface = ComposerSurface::Toolbar {
            id: "shout".into(),
            composer: id.clone(),
        };
        let drawn = |composer: ComposerSnapshot| composer.surfaces[&surface].clone().unwrap();
        show(&mut state, "one");
        let NeutralNode::Element { props, .. } = &drawn(latest(&updates).unwrap()).root else {
            panic!()
        };
        assert_eq!(props["title"], "one");
        // Typing redraws what reads the prompt, in the same instance.
        show(&mut state, "two");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let tree = loop {
            if let Some(composer) = latest(&updates) {
                break drawn(composer);
            }
            assert!(std::time::Instant::now() < deadline, "nothing was redrawn");
            std::thread::sleep(Duration::from_millis(5));
            state.drain_runtime_events();
        };
        let NeutralNode::Element { props, events, .. } = &tree.root else {
            panic!()
        };
        assert_eq!(props["title"], "two");
        state.process_command(PluginPanelCommand::DispatchUiEvent {
            plugin_id: ID.into(),
            panel_id: tree.panel_id.clone(),
            revision: tree.revision,
            handler_id: events["onPress"],
            payload: None,
        });
        let call = updates.try_iter().find_map(|event| match event {
            BridgeEvent::PluginComposerCall(call) => Some(call),
            _ => None,
        });
        let request = call.unwrap().request;
        assert_eq!(request.composer, id);
        let text = "TWO".to_owned();
        let expected = paseo_plugin_ui::PluginComposerCommand::SetPrompt { text };
        assert_eq!(request.command, expected);
        state.shutdown_all_runtimes();
    }

    #[test]
    fn row_badges_mount_once_per_workspace_of_the_host() {
        let source = r#"
            import {createElement} from "react";
            import {WorkspaceRowBadge} from "@getpaseo/plugin/client/ui";
            export default client => client.addWorkspaceRowBadgeItem({
                id: "state", title: "State", icon: "Gauge",
                Component({workspaceId, host, layout}) {
                    if (workspaceId === "quiet") return null;
                    if (workspaceId === "broken") throw new Error("boom");
                    return createElement(WorkspaceRowBadge, {label: [workspaceId, host.id, layout.compact].join()});
                },
            });
        "#;
        let bundle = serde_json::json!({
            "format": "paseo-rs.module-graph.v1",
            "graph": {
                "entry": "client.js",
                "modules": { "client.js": { "source": source, "resolved_imports": {}, "hash": "a" } }
            }
        })
        .to_string();
        let mut entry = catalog_entry("a");
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle));
        entry.client_bundle = Some(bundle);
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.server_id = "server".into();
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let directory = |ids: &[&str]| PluginPanelCommand::DirectoryChanged {
            panel_workspaces: BTreeMap::new(),
            entities: None,
            workspace_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        };
        state.process_command(directory(&["one", "quiet", "broken"]));
        state.catalog_loaded(vec![entry]);
        let latest = || {
            let Some(BridgeEvent::PluginPanelsUpdated { plugins }) = updates.try_iter().last()
            else {
                return None;
            };
            let badges = &plugins[0].row_badges;
            assert_eq!(badges[0].item.title, "State");
            Some(
                badges[0]
                    .trees
                    .iter()
                    .map(|(workspace, tree)| {
                        let NeutralNode::Element { props, .. } = &tree.root else {
                            panic!()
                        };
                        (
                            workspace.clone(),
                            props["label"].as_str().unwrap().to_owned(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let row = |id: &str, label: &str| (id.to_owned(), label.to_owned());
        assert_eq!(latest().unwrap(), [row("one", "one,server,false")]);
        let instance = |state: &SupervisorState| {
            state.entries[ID].row_badges[&("state".to_owned(), "one".to_owned())]
                .as_ref()
                .unwrap()
                .instance_id
        };
        let mounted = instance(&state);

        state.process_command(directory(&["one", "two"]));
        let both = [
            row("one", "one,server,false"),
            row("two", "two,server,false"),
        ];
        assert_eq!(latest().unwrap(), both);
        // The same directory again draws nothing new.
        state.process_command(directory(&["one", "two"]));
        assert!(latest().is_none());

        state.process_command(PluginPanelCommand::CompactChanged(true));
        assert_eq!(latest().unwrap()[0], row("one", "one,server,true"));
        assert_eq!(instance(&state), mounted);
        state.process_command(directory(&["two"]));
        assert_eq!(latest().unwrap(), [row("two", "two,server,true")]);
        state.shutdown_all_runtimes();
    }

    #[test]
    fn a_file_panel_is_mounted_per_tab_and_reads_through_the_bridge() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let (timelines, mut requests) = tokio_mpsc::unbounded_channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.timelines = timelines;
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("files");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {createElement} from "react";
            export default function contribute(client) {
                client.addFilePanel({id: "notes", title: "Notes", icon: "File", files: {extensions: ["md"]},
                    Component: ({file, tab, params}) => createElement("Pressable", {
                        label: `${file.path} ${file.size} ${params.lineStart ?? "-"}`,
                        onPress: () => { tab.setModified(true); tab.setState(null); }})});
                return () => {};
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);

        let mount = |tab: &str, line| FilePanelMount {
            plugin_id: ID.into(),
            panel_id: "notes".into(),
            workspace_id: "one".into(),
            workspace_name: "One".into(),
            input: paseo_plugin_ui::FilePanelInput {
                tab_id: tab.into(),
                path: "a.md".into(),
                absolute_path: "/w/a.md".into(),
                target: PluginFileTarget {
                    cwd: "/w".into(),
                    path: "a.md".into(),
                },
                line,
                ..Default::default()
            },
        };
        let (first, second) = (mount("first", None), mount("second", None));
        let mounts = |panels: &[&FilePanelMount]| {
            PluginPanelCommand::FilePanelsChanged(FilePanelMounts {
                panels: panels.iter().map(|mount| (*mount).clone()).collect(),
                tabs: panels
                    .iter()
                    .map(|mount| {
                        let tab = (mount.workspace_id.clone(), mount.input.path.clone());
                        (mount.input.tab_id.clone(), tab)
                    })
                    .collect(),
            })
        };
        state.process_command(mounts(&[&first, &second]));
        let label = |state: &SupervisorState, mount: &FilePanelMount| {
            let panel = state.entries[ID].file_panels.get(&mount.key())?;
            let NeutralNode::Element { props, .. } = &panel.tree.as_ref().unwrap().root else {
                return None;
            };
            Some(props["label"].as_str().unwrap().to_owned())
        };
        assert_eq!(label(&state, &first), None);
        for _ in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(5);
            let events = loop {
                match requests.try_recv() {
                    Ok(PluginTimelineCommand::File(PluginFileCommand::Watch {
                        events, ..
                    })) => break events,
                    _ => assert!(Instant::now() < deadline),
                }
                thread::sleep(Duration::from_millis(5));
            };
            events.send(RpcSubscriptionEvent::Ready);
            events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(
                serde_json::json!({"status": "ready", "size": 5, "modifiedAt": "now"}),
            ))));
        }
        let settle = |state: &mut SupervisorState, mount: &FilePanelMount, expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while label(state, mount).as_deref() != Some(expected) {
                assert!(Instant::now() < deadline, "{:?}", label(state, mount));
                thread::sleep(Duration::from_millis(5));
                state.drain_runtime_events();
            }
        };
        settle(&mut state, &first, "/w/a.md 5 -");
        settle(&mut state, &second, "/w/a.md 5 -");

        // Another line draws the same instance again; a closed tab unmounts its own.
        let instance = |state: &SupervisorState, mount: &FilePanelMount| {
            let panel = &state.entries[ID].file_panels[&mount.key()];
            panel.tree.as_ref().unwrap().instance_id
        };
        let kept = instance(&state, &first);
        let first = mount("first", Some((7, 7)));
        state.process_command(mounts(&[&first]));
        settle(&mut state, &first, "/w/a.md 5 7");
        assert_eq!(instance(&state, &first), kept);
        assert!(!state.entries[ID].file_panels.contains_key(&second.key()));

        let tree = state.entries[ID].file_panels[&first.key()].tree.clone();
        let tree = tree.unwrap();
        let NeutralNode::Element { events, .. } = &tree.root else {
            panic!()
        };
        let press = events["onPress"];
        state.dispatch_ui_event(ID, &tree.panel_id, tree.revision, press, None);
        state.drain_runtime_events();
        let update = updates.try_iter().find_map(|event| match event {
            BridgeEvent::PluginFileTab(update) => Some(update),
            _ => None,
        });
        assert_eq!(
            update,
            Some(FileTabUpdate {
                plugin_id: ID.into(),
                tab_id: "first".into(),
                modified: Some(true),
                title: None,
            })
        );

        // What the panel kept waits while another panel shows the file, and goes with the tab.
        let kept = |state: &SupervisorState, mount: &FilePanelMount| {
            let key = tab_state_key(&state.server_id, ID, &file_panel_tab(mount));
            lock(&state.settings).get(&key).cloned()
        };
        let hidden = |path: &str| {
            PluginPanelCommand::FilePanelsChanged(FilePanelMounts {
                panels: Vec::new(),
                tabs: [("first".to_owned(), ("one".to_owned(), path.to_owned()))].into(),
            })
        };
        assert_eq!(kept(&state, &first), Some(Value::Null));
        state.process_command(hidden("a.md"));
        assert_eq!(kept(&state, &first), Some(Value::Null));
        // The file is renamed meanwhile.
        let mut renamed = first.clone();
        renamed.input.path = "b.md".into();
        state.process_command(hidden("b.md"));
        assert_eq!(kept(&state, &first), None);
        assert_eq!(kept(&state, &renamed), Some(Value::Null));
        state.process_command(mounts(&[&renamed]));
        assert_eq!(kept(&state, &renamed), Some(Value::Null));
        state.process_command(hidden("b.md"));
        // Another plugin showed the file before the app was started again.
        let other = tab_state_key(&state.server_id, "other", &file_panel_tab(&renamed));
        let elsewhere = FilePanelMount {
            workspace_id: "two".into(),
            ..renamed.clone()
        };
        let elsewhere = tab_state_key(&state.server_id, ID, &file_panel_tab(&elsewhere));
        for key in [&other, &elsewhere] {
            let mut settings = lock(&state.settings);
            settings.save_device_setting(key.clone(), 1.into()).unwrap();
        }
        state.process_command(mounts(&[]));
        assert_eq!(kept(&state, &renamed), None);
        assert_eq!(lock(&state.settings).get(&other), None);
        assert_eq!(lock(&state.settings).get(&elsewhere), Some(&1.into()));
        state.shutdown_all_runtimes();
    }

    #[test]
    fn timeline_replaces_text_with_unchanged_handler_revision() {
        let mut entry = RuntimeEntry::empty();
        let key = PluginRowKey {
            server: "server".into(),
            agent: "alice".into(),
            plugin: ID.into(),
            item: "item".into(),
        };
        let input = PluginRowInput {
            compact: false,
            item: Arc::new(crate::timeline::PluginItem {
                id: key.item.clone(),
                plugin_id: key.plugin.clone(),
                kind: "build".into(),
                version: 1.into(),
                data: Value::Null,
            }),
            timestamp_ms: 0,
            theme: Default::default(),
            host_label: "Local".into(),
        };
        let first = crate::scenes::live_counter_tree(7, 0, 42);
        let next = crate::scenes::live_counter_tree(7, 1, 42);
        entry.timeline.insert(
            key.clone(),
            PluginRowSnapshot {
                input,
                tree: Some(first.into()),
            },
        );
        assert!(entry.apply_rendered_tree(next.clone()));
        assert_eq!(entry.timeline[&key].tree.as_deref(), Some(&next));
    }

    #[test]
    fn plugin_sidebar_tracks_screen_without_a_workspace() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("sidebar");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {createElement} from "react";
            export default function contribute(client) {
                client.addScreen({id:"z", title: params => params.name, Component({params, layout}) {
                    if (params.name === "Missing") throw new Error("missing record");
                    return createElement("Pressable", {label: String(layout.compact), onPress: () => window.open("https://paseo.sh")});
                }});
                for (const id of ["z", "a"]) {
                    client.addSidebarHeaderItem({id, title:id, Component({openScreen, currentScreen, layout}) {
                        if (currentScreen?.params.name === "Missing") throw new Error("missing item");
                        return createElement("SidebarRow", {
                            label: String(layout.compact),
                            active: currentScreen?.screenId === id,
                            onPress: () => openScreen({screenId:"z", params:{name:"Details"}})
                        });
                    }});
                }
                return () => {};
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        let snapshot = updates
            .try_iter()
            .filter_map(|event| match event {
                BridgeEvent::PluginPanelsUpdated { plugins } => Some(plugins),
                _ => None,
            })
            .last()
            .unwrap();
        assert_eq!(
            snapshot[0]
                .panels
                .iter()
                .filter(|p| p.location == "sidebar")
                .map(|p| p.panel_id.as_str())
                .collect::<Vec<_>>(),
            ["z", "a"]
        );
        let key = |location: &str| ("z".into(), location.to_owned());
        let handler = |panel: &PluginWorkspacePanelSnapshot| {
            let tree = panel.tree.as_ref().unwrap();
            let NeutralNode::Element { events, .. } = &tree.root else {
                panic!()
            };
            (tree.revision, events["onPress"])
        };
        let press = |state: &mut SupervisorState, location: &str| {
            let (revision, id) = handler(&state.entries[ID].panels[&key(location)]);
            state.dispatch_ui_event(ID, "z", revision, id, None);
            state.drain_runtime_events();
        };
        let active = |state: &SupervisorState| {
            let tree = state.entries[ID].panels[&key("sidebar")]
                .tree
                .as_ref()
                .unwrap();
            let NeutralNode::Element { props, .. } = &tree.root else {
                panic!()
            };
            props["active"].as_bool().unwrap()
        };
        assert!(!active(&state));
        // The UI clicks the first published row before it sees the registration refresh.
        let row = snapshot[0]
            .panels
            .iter()
            .find(|p| p.location == "sidebar" && p.panel_id == "z")
            .unwrap();
        let (revision, id) = handler(row);
        state.drain_runtime_events();
        let (current_revision, current_id) = handler(&state.entries[ID].panels[&key("sidebar")]);
        assert!(current_revision > revision);
        assert_eq!(current_id, id);
        state.dispatch_ui_event(ID, "z", revision, id, None);
        state.drain_runtime_events();
        let mut routes = updates.try_iter().filter_map(|event| match event {
            BridgeEvent::OpenPluginScreen(route) => Some(route),
            _ => None,
        });
        let route = routes.next().unwrap();
        assert!(routes.next().is_none());
        let nav = |current_screen, sidebar_visible| PluginPanelCommand::NavigationChanged {
            current_screen,
            sidebar_visible,
            hidden_items: BTreeSet::new(),
            sidebar_view: Default::default(),
        };
        state.process_command(nav(Some(route.clone()), true));
        assert!(active(&state));
        assert_eq!(state.entries[ID].panels[&key("screen")].title, "Details");
        press(&mut state, "screen");
        assert!(updates.try_iter().any(|event| matches!(event,
            BridgeEvent::OpenPluginUrl(url) if url == "https://paseo.sh")));
        let mut desktop = crate::state::State::default();
        let (commands, inputs) = channel();
        desktop.bridge_commands = Some(commands);
        desktop.sync_plugin_layout(599.0);
        assert!(inputs.try_recv().is_err());
        desktop.plugin_surfaces.push(row.clone());
        for (width, expected) in [(599.0, true), (600.0, false)] {
            desktop.sync_plugin_layout(width);
            desktop.sync_plugin_layout(if expected { 420.0 } else { 900.0 });
            let crate::bridge::BridgeCommand::PluginCompact(compact) = inputs.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(compact, expected);
            assert!(inputs.try_recv().is_err());
            state.process_command(PluginPanelCommand::CompactChanged(compact));
            for location in ["screen", "sidebar"] {
                let tree = state.entries[ID].panels[&key(location)]
                    .tree
                    .as_ref()
                    .unwrap();
                let NeutralNode::Element { props, .. } = &tree.root else {
                    panic!()
                };
                assert_eq!(props["label"], expected.to_string());
            }
        }
        let hide = |hidden: &[&str]| PluginPanelCommand::NavigationChanged {
            current_screen: Some(route.clone()),
            sidebar_visible: true,
            hidden_items: hidden
                .iter()
                .map(|id| (false, format!("plugin:{ID}:{id}")))
                .collect(),
            sidebar_view: Default::default(),
        };
        state.process_command(hide(&["z"]));
        assert!(
            !state.entries[ID]
                .active_panel_instances
                .contains_key(&key("sidebar"))
        );
        assert!(state.entries[ID].panels[&key("sidebar")].tree.is_none());
        state.process_command(hide(&[]));
        assert!(active(&state));
        let mut missing = route.clone();
        missing.params.insert("name".into(), "Missing".into());
        state.process_command(nav(Some(missing), true));
        for location in ["screen", "sidebar"] {
            let entry = &state.entries[ID];
            let panel = &entry.panels[&key(location)];
            assert!(panel.error.is_some());
            assert!(panel.tree.is_none());
            assert!(!entry.active_panel_instances.contains_key(&key(location)));
        }
        state.process_command(nav(Some(route), true));
        assert!(active(&state));
        press(&mut state, "screen");
        assert!(updates.try_iter().any(|event| matches!(event,
            BridgeEvent::OpenPluginUrl(url) if url == "https://paseo.sh")));
        state.process_command(nav(None, true));
        assert!(!active(&state));
        assert!(state.entries[ID].panels[&key("screen")].tree.is_none());
        state.process_command(nav(None, false));
        assert!(state.entries[ID].active_panel_instances.is_empty());
        assert!(state.entries[ID].panels[&key("sidebar")].tree.is_none());
        state.process_command(nav(None, true));
        // The new mount starts at the same revision but has a different handler.
        let (new_revision, new_id) = handler(&state.entries[ID].panels[&key("sidebar")]);
        assert_eq!(new_revision, revision);
        assert_ne!(new_id, id);
        state.dispatch_ui_event(ID, "z", revision, id, None);
        state.drain_runtime_events();
        assert!(
            !updates
                .try_iter()
                .any(|event| matches!(event, BridgeEvent::OpenPluginScreen(_)))
        );
        state.shutdown_all_runtimes();
    }

    #[test]
    fn open_settings_and_settings_changes_reach_the_owning_plugin() {
        let (control, mut requests) = tokio_mpsc::channel(64);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("settings");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {defineSettings} from "@getpaseo/plugin";
            import {useSettings} from "@getpaseo/plugin/client";
            import {createElement} from "react";
            import {z} from "zod";
            const display = defineSettings({id: "display", version: 1, scope: "host",
                schema: z.object({title: z.string()})});
            export default function contribute(client) {
                client.addSettingsScreen({id: "prefs", title: "Prefs", Component() { return null; }});
                client.addCommandCenterItem({ context: "workspace", id: "open", title: "Open",
                    onSelect({openSettings}) { openSettings("prefs"); }});
                client.addAction({id: "act", title: "Act", context: "global",
                    run({openSettings}) { openSettings("prefs"); }});
                client.addKeybinding({id: "key", action: "act", combo: "Mod+Shift+Y"});
                client.addSidebarHeaderItem({id: "row", title: "Row", Component() {
                    const s = useSettings(display);
                    return createElement("Text", null, s.status === "ready" ? s.values.title : s.status);
                }});
                return () => {};
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        state.drain_runtime_events();

        let action = PluginCommandRef::Action {
            run_id: 1,
            id: "act".into(),
            surfaces: vec![],
        };
        for command in [PluginCommandRef::Item("open".into()), action] {
            state.process_command(PluginPanelCommand::RunCommand {
                plugin_id: ID.into(),
                command,
                target: Default::default(),
            });
            state.drain_runtime_events();
        }
        let mut keys = Vec::new();
        let opened = updates
            .try_iter()
            .filter_map(|event| match event {
                BridgeEvent::PluginPanelsUpdated { mut plugins } => {
                    let shortcuts = plugins.remove(0).shortcuts;
                    keys.extend(shortcuts.keybindings.into_iter().map(|key| key.combo));
                    None
                }
                BridgeEvent::OpenPluginSettings {
                    plugin_id,
                    screen_id,
                } => Some((plugin_id, screen_id)),
                BridgeEvent::OpenPluginScreen(_) => panic!("openSettings must not push a screen"),
                _ => None,
            })
            .collect::<Vec<_>>();
        let prefs = (ID.to_owned(), "prefs".to_owned());
        assert_eq!(opened, [prefs.clone(), prefs]);
        assert_eq!(keys.first().map(String::as_str), Some("Mod+Shift+Y"));

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut next_read = |state: &mut SupervisorState| loop {
            state.drain_runtime_events();
            match requests.try_recv() {
                Ok(ControlCommand::InvokePluginRpc(request)) => return request,
                Ok(_) => {}
                Err(_) => {
                    assert!(Instant::now() < deadline, "no settings read was requested");
                    thread::sleep(EVENT_POLL);
                }
            }
        };
        let ready = |title: &str| {
            Ok(RpcOutput::Json(Some(serde_json::json!({
                "status": "ready", "revision": title, "values": {"title": title}
            }))))
        };
        let row_text = |state: &SupervisorState| {
            state.entries[ID].panels[&("row".into(), "sidebar".to_owned())]
                .tree
                .as_ref()
                .map(|tree| serde_json::to_string(&tree.root).unwrap())
                .unwrap_or_default()
        };
        let wait_for_text = |state: &mut SupervisorState, text: &str| {
            while !row_text(state).contains(text) {
                assert!(
                    Instant::now() < deadline,
                    "{} never showed {text}",
                    row_text(state)
                );
                thread::sleep(EVENT_POLL);
                state.drain_runtime_events();
            }
        };

        let first = next_read(&mut state);
        assert_eq!(
            (first.plugin_id.as_str(), first.method.as_str()),
            (ID, "settings.display.read")
        );
        first.completion.complete(ready("One"));
        wait_for_text(&mut state, "One");

        // Another plugin's or another definition's change reads nothing.
        for (plugin_id, settings_id) in [("other-plugin", "display"), (ID, "other")] {
            state.process_command(PluginPanelCommand::SettingsChanged {
                plugin_id: plugin_id.into(),
                settings_id: settings_id.into(),
            });
        }
        state.process_command(PluginPanelCommand::SettingsChanged {
            plugin_id: ID.into(),
            settings_id: "display".into(),
        });
        let second = next_read(&mut state);
        assert_eq!(second.method, "settings.display.read");
        second.completion.complete(ready("Two"));
        wait_for_text(&mut state, "Two");
        thread::sleep(EVENT_POLL * 5);
        state.drain_runtime_events();
        assert!(
            !std::iter::from_fn(|| requests.try_recv().ok())
                .any(|command| matches!(command, ControlCommand::InvokePluginRpc(_)))
        );
        state.shutdown_all_runtimes();
    }

    #[test]
    fn panels_label_their_tabs_and_sidebar_items_open_popovers() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("tabs");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {createElement, useState} from "react";
            export default function contribute(client) {
                client.addWorkspacePanel({id: "notes", title: "Notes", icon: "File", minWidth: 480,
                    Component({tab}) {
                        return createElement("Pressable", {label: String(tab.state), onPress() {
                            tab.setModified(true); tab.setTitle("Draft"); tab.setState("kept");
                        }});
                    }
                });
                const Details = ({close}) => {
                    const [count, setCount] = useState(0);
                    return createElement("Pressable", {label: String(count),
                        onPress: () => count ? close() : setCount(1)});
                };
                client.addSidebarHeaderItem({id: "item", title: "Item", Component({openPopover}) {
                    return createElement("SidebarRow", {label: "Item", onPress: () => openPopover(Details)});
                }});
                return () => {};
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        assert_eq!(state.entries[ID].error, None);
        type Key = (PluginPanelTarget, String);
        let notes: Key = ("notes".into(), "workspace".into());
        let label = |state: &SupervisorState, key: &Key| {
            let tree = state.entries[ID].panels.get(key)?.tree.as_ref()?;
            let NeutralNode::Element { props, .. } = &tree.root else {
                return None;
            };
            Some(props["label"].as_str()?.to_owned())
        };
        let press = |state: &mut SupervisorState, key: &Key| {
            let tree = state.entries[ID].panels[key].tree.clone().unwrap();
            let NeutralNode::Element { events, .. } = &tree.root else {
                panic!()
            };
            state.dispatch_ui_event(ID, &tree.panel_id, tree.revision, events["onPress"], None);
            state.drain_runtime_events();
        };
        let show = |workspace: &str, open: bool| PluginPanelCommand::WorkspaceChanged {
            theme: Default::default(),
            host_label: "Local".into(),
            workspace_id: workspace.into(),
            workspace_name: "Workspace".into(),
            open_panels: open
                .then(|| (ID.into(), "notes".into(), "workspace".into()))
                .into_iter()
                .collect(),
        };
        let tab = |state: &SupervisorState| {
            let panel = &state.entries[ID].panels[&notes];
            (panel.title.clone(), panel.modified, panel.min_width)
        };
        state.process_command(show("ws", true));
        assert_eq!(label(&state, &notes).as_deref(), Some("undefined"));
        assert_eq!(tab(&state), ("Notes".into(), false, Some(480)));
        press(&mut state, &notes);
        assert_eq!(tab(&state), ("Draft".into(), true, Some(480)));

        // The tab stays open while another workspace shows: its state outlives the component.
        state.process_command(show("other", false));
        state.process_command(show("ws", true));
        assert_eq!(label(&state, &notes).as_deref(), Some("kept"));
        assert_eq!(tab(&state), ("Notes".into(), false, Some(480)));
        state.process_command(show("ws", false));
        state.process_command(show("ws", true));
        assert_eq!(label(&state, &notes).as_deref(), Some("undefined"));

        state.process_command(PluginPanelCommand::NavigationChanged {
            current_screen: None,
            sidebar_visible: true,
            hidden_items: Default::default(),
            sidebar_view: Default::default(),
        });
        let item: Key = ("item".into(), "sidebar".into());
        let popover: Key = (
            popover_id("sidebar", "item").as_str().into(),
            SIDEBAR_POPOVER.into(),
        );
        press(&mut state, &item);
        assert_eq!(label(&state, &popover).as_deref(), Some("0"));
        press(&mut state, &popover);
        assert_eq!(label(&state, &popover).as_deref(), Some("1"));
        press(&mut state, &popover);
        assert_eq!(label(&state, &popover), None);
        press(&mut state, &item);
        assert_eq!(label(&state, &popover).as_deref(), Some("0"));
        state.process_command(PluginPanelCommand::CloseSidebarPopover {
            plugin_id: ID.into(),
        });
        assert!(!state.entries[ID].panels.contains_key(&popover));
        state.shutdown_all_runtimes();
    }

    #[test]
    fn a_chosen_sidebar_view_runs_while_the_sidebar_shows_it() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("board");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {createElement, useState} from "react";
            export default function contribute(client) {
                let presses = 0;
                client.addSidebarView({id: "board", title: "Board", Component({active}) {
                    const [broken, setBroken] = useState(false);
                    if (broken) throw new Error("broken");
                    const label = [client.sidebarView.isActive("board"), active.workspace?.hostId, active.workspace?.id].join();
                    return createElement("Pressable", {label, onPress: () => {
                        presses += 1;
                        if (presses === 1) client.sidebarView.toggle("board");
                        if (presses === 2) throw new Error("a handler alone keeps the view");
                        if (presses === 3) setBroken(true);
                    }});
                }});
                return () => {};
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        assert_eq!(state.entries[ID].error, None);

        let selection = format!("{ID}/board");
        let show = |selection: Option<&str>, workspace_id: &str, sidebar_visible: bool| {
            PluginPanelCommand::NavigationChanged {
                current_screen: None,
                sidebar_visible,
                hidden_items: Default::default(),
                sidebar_view: SidebarViewMount {
                    drawn_by: None,
                    selection: selection.map(str::to_owned),
                    server_id: "shown".into(),
                    workspace_id: workspace_id.into(),
                    agent_id: None,
                },
            }
        };
        let key: (PluginPanelTarget, String) = ("view:board".into(), SIDEBAR_VIEW.into());
        let tree = |state: &SupervisorState| state.entries[ID].panels.get(&key)?.tree.clone();
        // Settings offers it by its title, also while it is not shown.
        let listed = |state: &SupervisorState| {
            updates.try_iter().for_each(drop);
            state.emit_snapshot();
            updates.try_iter().any(|event| match event {
                BridgeEvent::PluginPanelsUpdated { plugins } => {
                    let mut surfaces = plugins.iter().flat_map(|plugin| &plugin.panels);
                    surfaces.any(|view| view.location == SIDEBAR_VIEW && view.title == "Board")
                }
                _ => false,
            })
        };
        assert!(tree(&state).is_none());
        assert!(listed(&state));

        state.process_command(show(Some(&selection), "ws", true));
        let mounted = tree(&state).unwrap();
        let NeutralNode::Element { props, .. } = &mounted.root else {
            panic!()
        };
        assert_eq!(props["label"], "true,shown,ws");
        let press = |state: &mut SupervisorState| {
            let tree = tree(state).unwrap();
            let NeutralNode::Element { events, .. } = &tree.root else {
                panic!()
            };
            state.dispatch_ui_event(ID, &tree.panel_id, tree.revision, events["onPress"], None);
            state.drain_runtime_events();
        };
        assert!(listed(&state));
        press(&mut state);
        assert!(updates.try_iter().any(|event| matches!(
            event,
            BridgeEvent::PluginSidebarView(SidebarViewEvent::Selected(None))
        )));
        // Only a render that fails breaks the view, until it is shown again.
        let error = |state: &SupervisorState| state.entries[ID].panels[&key].error.clone();
        press(&mut state);
        assert_eq!(error(&state), None);
        press(&mut state);
        assert!(tree(&state).is_none());
        assert!(error(&state).unwrap().contains("broken"));
        state.process_command(show(None, "ws", true));

        for hidden in [
            show(None, "ws", true),
            show(Some("other/board"), "ws", true),
            show(Some(&selection), "ws", false),
        ] {
            state.process_command(show(Some(&selection), "ws", true));
            assert!(tree(&state).is_some());
            state.process_command(hidden);
            assert!(tree(&state).is_none());
        }
        state.shutdown_all_runtimes();
    }

    #[test]
    fn agent_panel_dispatch_and_unmount_follow_the_exact_target() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("agent");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"import {createElement, useState} from "react";
            export default function contribute(client) {
                const remove = client.addAgentPanel({id: "details", title: "Details",
                    Component({agentId}) {
                        const [count, setCount] = useState(0);
                        return createElement("Pressable", {onPress: () => setCount(count + 1)},
                            agentId + ":" + count);
                    }
                });
                client.openPanel("details", {workspaceId:" ws ", agentId:" a "});
                return remove;
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        // A background workspace is absent from plugin enumeration.
        let membership = |workspace: &str| {
            BTreeMap::from([
                ("a".into(), workspace.to_owned()),
                ("b".into(), "ws".into()),
            ])
        };
        state.replace_panel_workspaces(membership("ws"));
        state.catalog_loaded(vec![catalog]);
        assert_eq!(state.entries[ID].error, None);
        state.drain_runtime_events();
        assert!(updates.try_iter().any(|event| matches!(event,
            BridgeEvent::OpenPluginPanel {
                agent_panel: true, workspace_id: Some(ws), agent_id: Some(agent), ..
            } if ws == "ws" && agent == "a"
        )));
        assert!(state.entries[ID].panels.is_empty());
        let key = |agent: &str| {
            (
                PluginPanelTarget {
                    panel_id: "details".into(),
                    agent_id: Some(agent.into()),
                },
                "workspace".to_owned(),
            )
        };
        let mount = |ids: &[&str]| PluginPanelCommand::WorkspaceChanged {
            theme: Default::default(),
            host_label: "Local".into(),
            workspace_id: "ws".into(),
            workspace_name: "Workspace".into(),
            open_panels: ids
                .iter()
                .map(|id| {
                    let (target, location) = key(id);
                    (ID.into(), target, location)
                })
                .collect(),
        };
        let tree =
            |s: &SupervisorState, id: &str| s.entries[ID].panels[&key(id)].tree.clone().unwrap();
        state.process_command(mount(&["a", "b"]));
        let a = tree(&state, "a");
        let b = tree(&state, "b");
        assert_ne!(a.instance_id, b.instance_id);
        let NeutralNode::Element { events, .. } = &b.root else {
            panic!()
        };
        state.dispatch_ui_event(ID, "details", b.revision, events["onPress"], None);
        state.drain_runtime_events();
        assert_eq!(tree(&state, "a"), a);
        let b_updated = tree(&state, "b");
        assert!(
            serde_json::to_string(&b_updated.root)
                .unwrap()
                .contains("b:1")
        );

        state.replace_panel_workspaces(membership("elsewhere"));
        let entry = &state.entries[ID];
        assert!(!entry.active_panel_instances.contains_key(&key("a")));
        assert!(entry.panels[&key("a")].tree.is_none());
        assert_eq!(
            entry.panels[&key("a")].error.as_deref(),
            Some("プラグインを利用できません")
        );
        state.replace_panel_workspaces(membership("ws"));
        assert_ne!(tree(&state, "a").instance_id, a.instance_id);
        state.process_command(mount(&["b"]));
        assert!(!state.entries[ID].panels.contains_key(&key("a")));
        assert_eq!(tree(&state, "b").instance_id, b.instance_id);
        assert!(
            serde_json::to_string(&tree(&state, "b").root)
                .unwrap()
                .contains("b:1")
        );
        state.shutdown_all_runtimes();
    }

    #[test]
    fn timeline_transformers_reach_the_view_through_the_plugins() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("transform");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"export default function contribute(client) {
                return client.addTimelineTransformer({id: "calls", query: {itemType: "tool_call"},
                    transform({item, phase}) {
                        const {callId, name, mcp, detail, metadata, status, error} = item;
                        return {items: [{type: "plugin", kind: "call", version: 1,
                            data: {callId, name, mcp, detail, status, error, phase}}]};
                    }});
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        let snapshots = updates.try_iter().filter_map(|event| match event {
            BridgeEvent::PluginPanelsUpdated { plugins } => Some(plugins),
            _ => None,
        });
        let mut view = crate::state::State::default();
        view.plugin_runtime_snapshots = snapshots.last().unwrap();
        let (commands, sent) = channel();
        view.bridge_commands = Some(commands);

        let detail = paseo_protocol::ToolCallDetail::Unknown {
            input: serde_json::json!({"query": "rust"}),
            output: Value::Null,
        };
        let source = crate::timeline::ToolSource {
            detail,
            json_previews: [None, None],
            cwd: None,
            metadata: Default::default(),
            mcp: Some(paseo_protocol::McpToolIdentity {
                server: "docs".into(),
                tool: "search".into(),
            }),
            error: None,
        };
        let status = crate::timeline::ToolStatus::Running;
        let tool = crate::bridge::tool_display("c", "mcp__docs__search", &source, status, None);
        let row = crate::timeline::TimelineEntry {
            id: "row".into(),
            kind: crate::timeline::TimelineKind::Tool,
            tool: Some(Box::new(tool)),
            tool_source: Some(source.into()),
            turn_id: Some("turn".into()),
            ..Default::default()
        };
        crate::timeline_transform::sync(&view, "", "agent", std::slice::from_ref(&row), true);
        let Ok(crate::bridge::BridgeCommand::TransformTimeline(request)) = sent.try_recv() else {
            panic!("nothing was sent")
        };
        state.process_command(PluginPanelCommand::TransformTimeline(request));
        let Some(BridgeEvent::TimelineTransformed(rows)) = updates.try_iter().last() else {
            panic!("no answer")
        };
        view.timeline_transforms.get_mut().apply(*rows);
        let shown = crate::timeline_transform::sync(&view, "", "agent", &[row], true);
        let entry = &shown["row"][0];
        assert_eq!(entry.turn_id.as_deref(), Some("turn"));
        assert_eq!(
            entry.plugin.as_ref().unwrap().data,
            serde_json::json!({
                "callId": "c",
                "name": "mcp__docs__search",
                "mcp": {"server": "docs", "tool": "search"},
                "detail": {"type": "unknown", "input": {"query": "rust"}, "output": null},
                "status": "running",
                "error": null,
                "phase": "streaming",
            })
        );
        state.shutdown_all_runtimes();
    }

    #[test]
    fn timeline_renderer_projects_replacements_and_falls_back_for_unknown_kind() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.server_id = "server".into();
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut catalog = catalog_entry("timeline");
        let mut bundle: Value =
            serde_json::from_str(catalog.client_bundle.as_ref().unwrap()).unwrap();
        bundle["graph"]["modules"]["client.js"]["source"] = Value::from(
            r#"
            import { createElement } from "react";
            export default function contribute(client) {
                return client.addTimelineRenderer({
                    kind: "build", version: 1,
                    schema: {safeParse(data) { return {success: data !== "invalid", data}; }},
                    Component({agentId, item, theme, layout}) {
                        return createElement("Text", null, agentId + ":" + item.data + theme.colors.surface0 + ":" + layout.compact);
                    }
                });
            }"#,
        );
        catalog.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(&bundle.to_string()));
        catalog.client_bundle = Some(bundle.to_string());
        state.catalog_loaded(vec![catalog]);
        let key = PluginRowKey {
            server: "server".into(),
            agent: "alice".into(),
            plugin: ID.into(),
            item: "item".into(),
        };
        let mut render = |kind: &str, data: &str, dark: bool, width: f32| {
            let input = PluginRowInput {
                compact: crate::view::is_compact(width),
                item: Arc::new(crate::timeline::PluginItem {
                    id: key.item.clone(),
                    plugin_id: key.plugin.clone(),
                    kind: kind.into(),
                    version: 1.into(),
                    data: Value::from(data),
                }),
                timestamp_ms: 1000,
                theme: crate::theme::PluginTheme::new(dark, Default::default()),
                host_label: "Local".into(),
            };
            state.process_command(PluginPanelCommand::TimelineRows(PluginRows::from([(
                key.clone(),
                input,
            )])));
            let Some(BridgeEvent::PluginPanelsUpdated { plugins }) = updates.try_iter().last()
            else {
                panic!("missing snapshot")
            };
            assert!(plugins[0].error.is_none(), "{:?}", plugins[0].error);
            plugins[0]
                .timeline
                .get(&key)
                .and_then(|row| row.tree.clone())
        };
        for (value, dark, width, compact) in [
            ("started", true, 599.0, true),
            ("done", true, 599.0, true),
            ("done", false, 599.0, true),
            ("done", false, 600.0, false),
        ] {
            let tree = render("build", value, dark, width).unwrap();
            let color = crate::theme::theme(dark).surface0.hex();
            assert!(
                serde_json::to_string(&tree.root)
                    .unwrap()
                    .contains(&format!("alice:{value}{color}:{compact}"))
            );
        }
        assert!(render("build", "invalid", false, 600.0).is_none());
        assert!(render("missing", "done", true, 600.0).is_none());
        state.shutdown_all_runtimes();
    }

    #[test]
    fn reconnect_starts_runtime_from_hash_only_catalog() {
        let temp = tempfile::tempdir().unwrap();
        let mut entry = catalog_entry("cached");
        let hash = crate::plugin_bundle_cache::digest(entry.client_bundle.as_ref().unwrap());
        entry.client_bundle_hash = Some(hash.clone());
        assert!(BundleCache::load(temp.path(), "server").reconcile(&mut [entry.clone()]));

        let (control, mut requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.catalog_cache = BundleCache::load(temp.path(), "server");
        state.replace_plugins(vec![plugin()]);
        let ControlCommand::FetchPluginCatalog {
            cached_client_bundles,
        } = requests.try_recv().unwrap()
        else {
            panic!("expected catalog request");
        };
        assert_eq!(cached_client_bundles[0].id, entry.id);
        assert_eq!(cached_client_bundles[0].client_bundle_hash, hash);
        entry.client_bundle = None;
        state.catalog_loaded(vec![entry]);
        assert!(state.entries[ID].runtime.is_some());
        state.shutdown_all_runtimes();
    }

    #[test]
    fn missing_bundle_retries_once_without_cached_hashes() {
        let (control, mut requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        let mut entry = catalog_entry("empty");
        entry.client_bundle = Some(String::new());
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(""));
        assert!(state.catalog_cache.reconcile(&mut [entry.clone()]));
        state.replace_plugins(vec![plugin()]);
        assert!(
            matches!(requests.try_recv(), Ok(ControlCommand::FetchPluginCatalog { cached_client_bundles }) if cached_client_bundles.len() == 1)
        );
        entry.client_bundle = None;
        entry.client_bundle_hash = Some("different".into());
        state.catalog_loaded(vec![entry.clone()]);
        assert!(
            matches!(requests.try_recv(), Ok(ControlCommand::FetchPluginCatalog { cached_client_bundles }) if cached_client_bundles.is_empty())
        );
        state.catalog_loaded(vec![entry]);
        assert!(requests.try_recv().is_err());
        assert!(
            state.entries[ID]
                .error
                .as_ref()
                .unwrap()
                .contains("含まれていません")
        );
    }

    #[test]
    fn incompatible_plugin_reports_its_error_without_asking_for_approval() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.replace_plugins(vec![plugin()]);
        let clients = || {
            updates.try_iter().find_map(|event| match event {
                BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(ids)) => Some(ids),
                _ => None,
            })
        };
        let mut entry = catalog_entry("incompatible");
        entry.requirements = Some(PluginRequirements {
            app: Some(">=99.0.0".into()),
            paseo: None,
        });
        state.catalog_loaded(vec![entry]);
        assert_eq!(clients(), Some(BTreeSet::new()));
        assert!(is_app_requirement_error(
            state.entries[ID].error.as_deref().unwrap()
        ));
        assert!(state.entries[ID].runtime.is_none());
        let snapshots = updates.try_iter().filter_map(|event| match event {
            BridgeEvent::PluginPanelsUpdated { plugins } => Some(plugins),
            _ => None,
        });
        // Not even a theme of an earlier version stays.
        assert_eq!(snapshots.last().unwrap()[0].themes, Some(Vec::new()));

        // A compatible update still waits for approval.
        state.catalog_loaded(vec![catalog_entry("compatible")]);
        assert_eq!(clients(), Some(BTreeSet::from([ID.into()])));
        assert!(state.entries.is_empty());
    }

    #[test]
    fn bypass_runs_blocked_plugins_until_it_is_turned_off() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.replace_plugins(vec![plugin()]);
        let set = |bypass| PluginPanelCommand::SetPluginApprovals {
            allowed: BTreeSet::new(),
            bypass,
        };
        state.catalog_loaded(vec![catalog_entry("blocked")]);
        assert!(state.entries.is_empty());

        state.process_command(set(true));
        state.catalog_loaded(vec![catalog_entry("bypass")]);
        assert!(state.entries[ID].runtime.is_some());

        state.process_command(set(false));
        assert!(state.pending_shutdowns.contains_key(ID));
        state.catalog_loaded(vec![catalog_entry("bypass")]);
        assert!(state.entries.is_empty());
    }

    #[test]
    fn server_only_plugin_skips_incompatible_app_requirement() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        let mut entry = catalog_entry("empty");
        entry.client_bundle = Some(String::new());
        entry.client_bundle_hash = Some(crate::plugin_bundle_cache::digest(""));
        entry.requirements = Some(PluginRequirements {
            app: None,
            paseo: Some("<0.20.0".into()),
        });
        state.catalog_loaded(vec![entry]);

        let entry = &state.entries[ID];
        assert!(entry.error.is_none());
        assert!(entry.runtime.is_none());
        assert!(entry.pending_start.is_none());
    }

    #[test]
    fn slow_shutdown_blocks_reload_until_worker_exits_then_starts_only_latest_bundle() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        let (timelines, _pending) = tokio_mpsc::unbounded_channel();
        state.timelines = timelines;
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![catalog_entry("old")]);
        let host = state.entries[ID].host.clone().unwrap();
        // The real worker must take this lock in cancel_rpc before cleanup.
        let subscriptions = lock(&host.subscriptions);
        while updates.try_recv().is_ok() {}

        state.process_command(reload());
        state.catalog_loaded(vec![catalog_entry("old")]);
        assert!(state.entries[ID].runtime.is_none());
        assert!(state.entries[ID].pending_start.is_some());
        state.process_command(reload());
        assert!(state.entries[ID].pending_start.is_none());
        state.catalog_loaded(vec![catalog_entry("latest")]);
        assert!(state.entries[ID].runtime.is_none());

        let (commands, receiver) = channel();
        let supervisor = thread::spawn(move || state.run(receiver));
        let deadline = Instant::now() + Duration::from_secs(5);
        let next_snapshot = || loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match updates.recv_timeout(remaining).unwrap() {
                BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(_)) => continue,
                BridgeEvent::PluginPanelsUpdated { mut plugins } => break plugins.pop().unwrap(),
                _ => panic!("expected plugin snapshot"),
            }
        };
        loop {
            let snapshot = next_snapshot();
            assert!(snapshot.command_center_items.is_empty());
            assert!(!snapshot.last_shutdown_cleanup_invoked);
            if snapshot
                .error
                .as_deref()
                .is_some_and(|message| message.contains("終了処理がタイムアウトしました"))
            {
                break;
            }
        }
        drop(subscriptions);
        let BridgeEvent::PluginGallery(PluginGalleryUpdate::RuntimeDetails(id, details)) = updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        else {
            panic!("expected previous cleanup details");
        };
        assert_eq!(id, ID);
        let details = details.take(&id).unwrap();
        assert!(details.cleanup_error.unwrap().contains("cleanup marker"));
        let restarted = next_snapshot();
        assert!(restarted.last_shutdown_cleanup_invoked);
        assert_eq!(restarted.command_center_items[0].title, "latest");
        assert!(restarted.error.unwrap().contains("cleanup marker"));
        commands.send(PluginPanelCommand::Shutdown).unwrap();
        supervisor.join().unwrap();
    }

    #[test]
    fn removal_preserves_shutdown_and_catalog_stops_cancel_deferred_starts() {
        let (control, _requests) = tokio_mpsc::channel(8);
        let (events, _updates) = channel();
        let mut state = SupervisorState::new(control, events, Arc::new(|| {}));
        let (timelines, _pending) = tokio_mpsc::unbounded_channel();
        state.timelines = timelines;
        state.approved_plugins.insert(ID.into());
        state.replace_plugins(vec![plugin()]);
        state.catalog_loaded(vec![catalog_entry("old")]);
        let host = state.entries[ID].host.clone().unwrap();
        let subscriptions = lock(&host.subscriptions);
        state.replace_plugins(vec![]);
        assert!(!state.entries.contains_key(ID));
        assert!(state.pending_shutdowns.contains_key(ID));
        // Complete the catalog refresh that prunes the removed plugin's cached bundle.
        state.catalog_loaded(vec![]);
        state.replace_plugins(vec![plugin()]);

        let mut invalid = catalog_entry("invalid");
        // Non-JSON sources are JavaScript factories evaluated after shutdown.
        invalid.client_bundle = Some(r#"{"format":"unsupported"}"#.into());
        invalid.client_bundle_hash = None;
        let mut empty = catalog_entry("empty");
        empty.client_bundle = Some(String::new());
        empty.client_bundle_hash = None;
        let mut incompatible = catalog_entry("incompatible");
        incompatible.requirements = Some(PluginRequirements {
            app: None,
            paseo: Some(">=99.0.0".into()),
        });
        for catalog in [vec![], vec![invalid], vec![empty], vec![incompatible]] {
            state.catalog_loaded(vec![catalog_entry("reinstalled")]);
            assert!(state.entries[ID].runtime.is_none());
            assert!(state.entries[ID].pending_start.is_some());
            state.catalog_loaded(catalog);
            assert!(state.entries[ID].pending_start.is_none());
            assert!(state.pending_shutdowns.contains_key(ID));
        }
        drop(subscriptions);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.pending_shutdowns.is_empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(EVENT_POLL);
            state.poll_shutdowns();
        }
        assert!(state.entries[ID].runtime.is_none());
        assert!(is_app_requirement_error(
            state.entries[ID].error.as_deref().unwrap()
        ));
    }
}
