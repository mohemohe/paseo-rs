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
use std::time::Duration;

use paseo_plugin_runtime::RuntimeModuleGraph;
use paseo_plugin_ui::{
    AgentEventSink, AgentListInvocation, ClientPluginBundle, HostCallError, HostCompletion,
    NeutralNode, PanelRenderInput, PluginAgent, PluginAgentUpdate, PluginClientHost, PluginUiEvent,
    PluginUiRuntime, RpcInvocation,
};
use paseo_protocol::{PluginCatalogCachedClientBundle, PluginCatalogEntry};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;

use crate::state::{
    PluginActionKind, PluginActionOutcome, PluginInstallation, PluginRuntimeSnapshot, PluginStatus,
    PluginWorkspacePanelSnapshot,
};

use crate::bridge::{BridgeEvent, BridgeWaker, ControlCommand, PluginRpcControlRequest, emit};

const EVENT_POLL: Duration = Duration::from_millis(20);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(650);
const SUPERVISOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(900);
const CLIENT_BUNDLE_FORMAT: &str = "paseo-rs.module-graph.v1";

pub(crate) enum PluginPanelCommand {
    PluginsReplaced(Vec<PluginInstallation>),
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
    AgentsChanged(Vec<PluginAgent>),
    WorkspaceChanged {
        workspace_id: String,
        workspace_name: String,
    },
    DispatchUiEvent {
        plugin_id: String,
        panel_id: String,
        revision: u64,
        handler_id: u64,
    },
    /// Runs a plugin composer pill's press handler (`press_composer_pill`).
    PressComposerPill {
        plugin_id: String,
        pill_key: String,
    },
    Shutdown,
}

/// Owner of the dedicated plugin panel supervisor thread. Dropping it requests bounded
/// cleanup; if a plugin runtime wedges, the supervisor is detached rather than blocking callers.
pub(crate) struct PluginPanelSupervisor {
    commands: Sender<PluginPanelCommand>,
    done: Option<Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PluginPanelSupervisor {
    pub(crate) fn spawn(
        control_commands: tokio_mpsc::Sender<ControlCommand>,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> io::Result<Self> {
        let (commands, command_receiver) = channel();
        let (done, done_receiver) = channel();
        let thread = thread::Builder::new()
            .name("paseo-desktop-plugin-panels".to_owned())
            .spawn(move || {
                let supervisor = SupervisorState::new(control_commands, events, waker);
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

struct CachedClientBundle {
    hash: String,
    bundle: ClientPluginBundle,
}

struct ActivePanelInstance {
    instance_id: u64,
    workspace_id: String,
}

struct RuntimeEntry {
    bundle_hash: Option<String>,
    error: Option<String>,
    last_shutdown_cleanup_invoked: bool,
    host: Option<Arc<DesktopPluginHost>>,
    runtime: Option<PluginUiRuntime>,
    panels: BTreeMap<String, PluginWorkspacePanelSnapshot>,
    active_panel_instances: BTreeMap<String, ActivePanelInstance>,
}

impl RuntimeEntry {
    fn empty() -> Self {
        Self {
            bundle_hash: None,
            error: None,
            last_shutdown_cleanup_invoked: false,
            host: None,
            runtime: None,
            panels: BTreeMap::new(),
            active_panel_instances: BTreeMap::new(),
        }
    }
}

struct SupervisorState {
    control_commands: tokio_mpsc::Sender<ControlCommand>,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    plugins: BTreeMap<String, PluginInstallation>,
    entries: BTreeMap<String, RuntimeEntry>,
    catalog_cache: BTreeMap<String, CachedClientBundle>,
    restart_pending: BTreeSet<String>,
    catalog_in_flight: bool,
    catalog_stale: bool,
    agents: Vec<PluginAgent>,
    workspace_input: Option<PanelRenderInput>,
}

impl SupervisorState {
    fn new(
        control_commands: tokio_mpsc::Sender<ControlCommand>,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        Self {
            control_commands,
            events,
            waker,
            plugins: BTreeMap::new(),
            entries: BTreeMap::new(),
            catalog_cache: BTreeMap::new(),
            restart_pending: BTreeSet::new(),
            catalog_in_flight: false,
            catalog_stale: false,
            agents: Vec::new(),
            workspace_input: None,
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
            self.drain_runtime_events();
        }
        self.shutdown_all_runtimes();
    }

    fn process_command(&mut self, command: PluginPanelCommand) {
        match command {
            PluginPanelCommand::PluginsReplaced(plugins) => self.replace_plugins(plugins),
            PluginPanelCommand::PluginActionFinished {
                plugin_id,
                action,
                outcome,
            } => {
                if action == PluginActionKind::Reload
                    && matches!(outcome, PluginActionOutcome::Succeeded)
                {
                    self.restart_pending.insert(plugin_id);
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
                    self.mark_desired_error(format!("Plugin catalog request failed: {message}"));
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::AgentsChanged(agents) => self.replace_agents(agents),
            PluginPanelCommand::WorkspaceChanged {
                workspace_id,
                workspace_name,
            } => {
                if workspace_id.is_empty() {
                    return;
                }
                let input = PanelRenderInput::new(workspace_id, workspace_name);
                if self.workspace_input.as_ref() != Some(&input) {
                    self.workspace_input = Some(input);
                    self.render_all_panels();
                    self.emit_snapshot();
                }
            }
            PluginPanelCommand::DispatchUiEvent {
                plugin_id,
                panel_id,
                revision,
                handler_id,
            } => self.dispatch_ui_event(&plugin_id, &panel_id, revision, handler_id),
            PluginPanelCommand::PressComposerPill {
                plugin_id,
                pill_key,
            } => self.press_composer_pill(&plugin_id, &pill_key),
            PluginPanelCommand::Shutdown => {}
        }
    }

    fn desired_plugin_ids(&self) -> Vec<String> {
        self.plugins
            .values()
            .filter(|plugin| plugin.enabled && plugin.status == PluginStatus::Running)
            .map(|plugin| plugin.id.clone())
            .collect()
    }

    fn replace_plugins(&mut self, plugins: Vec<PluginInstallation>) {
        self.plugins = plugins
            .into_iter()
            .map(|plugin| (plugin.id.clone(), plugin))
            .collect();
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
            if let Some(mut entry) = self.entries.remove(&plugin_id) {
                stop_runtime_entry(&mut entry);
            }
        }
        for plugin_id in &desired {
            self.entries
                .entry(plugin_id.clone())
                .or_insert_with(RuntimeEntry::empty);
        }
        self.catalog_cache
            .retain(|plugin_id, _| desired.contains(plugin_id));
        if desired.is_empty() {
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
        let desired = self.desired_plugin_ids();
        let cached = desired
            .iter()
            .filter_map(|plugin_id| {
                let cached = self.catalog_cache.get(plugin_id)?;
                let id = paseo_protocol::PluginId::new(plugin_id.clone()).ok()?;
                Some(PluginCatalogCachedClientBundle {
                    id,
                    client_bundle_hash: cached.hash.clone(),
                })
            })
            .collect::<Vec<_>>();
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
                "Plugin catalog request could not be queued for the daemon".to_owned(),
            );
        }
    }

    fn catalog_loaded(&mut self, catalog: Vec<PluginCatalogEntry>) {
        self.catalog_in_flight = false;
        if self.catalog_stale {
            self.catalog_stale = false;
            self.request_catalog();
            return;
        }

        let catalog = catalog
            .into_iter()
            .map(|entry| (entry.id.as_str().to_owned(), entry))
            .collect::<BTreeMap<_, _>>();
        for plugin_id in self.desired_plugin_ids() {
            let Some(catalog_entry) = catalog.get(&plugin_id) else {
                if let Some(entry) = self.entries.get_mut(&plugin_id) {
                    stop_runtime_entry(entry);
                    entry.error =
                        Some("The running plugin is absent from the daemon catalog".to_owned());
                }
                continue;
            };
            self.reconcile_catalog_entry(&plugin_id, catalog_entry);
        }
        self.emit_snapshot();
    }

    fn reconcile_catalog_entry(&mut self, plugin_id: &str, catalog_entry: &PluginCatalogEntry) {
        let hash = catalog_entry.client_bundle_hash.clone();
        let force_restart = self.restart_pending.remove(plugin_id);
        let unchanged_running = self.entries.get(plugin_id).is_some_and(|entry| {
            entry.runtime.is_some() && hash.is_some() && entry.bundle_hash == hash && !force_restart
        });
        if unchanged_running {
            return;
        }

        let bundle = match self.resolve_client_bundle(plugin_id, catalog_entry) {
            Ok(Some(bundle)) => bundle,
            Ok(None) => {
                if let Some(entry) = self.entries.get_mut(plugin_id) {
                    stop_runtime_entry(entry);
                    entry.bundle_hash = hash;
                    entry.error = None;
                }
                return;
            }
            Err(message) => {
                if let Some(entry) = self.entries.get_mut(plugin_id) {
                    stop_runtime_entry(entry);
                    entry.bundle_hash = hash;
                    entry.error = Some(message);
                }
                return;
            }
        };

        self.start_runtime(plugin_id, bundle, hash);
    }

    fn resolve_client_bundle(
        &mut self,
        plugin_id: &str,
        catalog_entry: &PluginCatalogEntry,
    ) -> Result<Option<ClientPluginBundle>, String> {
        let hash = catalog_entry.client_bundle_hash.clone();
        if let Some(raw) = catalog_entry.client_bundle.as_deref() {
            if raw.is_empty() {
                return Ok(None);
            }
            let graph = decode_client_bundle(raw)?;
            let bundle = ClientPluginBundle {
                plugin_id: plugin_id.to_owned(),
                client: graph,
            };
            if let Some(hash) = hash {
                self.catalog_cache.insert(
                    plugin_id.to_owned(),
                    CachedClientBundle {
                        hash,
                        bundle: bundle.clone(),
                    },
                );
            }
            return Ok(Some(bundle));
        }

        let Some(hash) = hash else {
            return Err(
                "The daemon omitted the plugin client bundle without supplying its hash".to_owned(),
            );
        };
        let Some(cached) = self.catalog_cache.get(plugin_id) else {
            return Err(
                "The daemon omitted the plugin client bundle, but no cached copy exists".to_owned(),
            );
        };
        if cached.hash != hash {
            return Err(format!(
                "The daemon omitted the plugin client bundle for hash {hash}, but the cache holds {}",
                cached.hash
            ));
        }
        Ok(Some(cached.bundle.clone()))
    }

    fn start_runtime(&mut self, plugin_id: &str, bundle: ClientPluginBundle, hash: Option<String>) {
        let shutdown = self
            .entries
            .get_mut(plugin_id)
            .map(stop_runtime_entry)
            .unwrap_or_default();
        let host = Arc::new(DesktopPluginHost::new(
            plugin_id.to_owned(),
            self.control_commands.clone(),
        ));
        host.replace_agents(self.agents.clone());
        let runtime = match PluginUiRuntime::start_bundle_with_host(bundle, host.clone()) {
            Ok(runtime) => runtime,
            Err(error) => {
                if let Some(entry) = self.entries.get_mut(plugin_id) {
                    entry.host = None;
                    entry.runtime = None;
                    entry.bundle_hash = hash;
                    entry.last_shutdown_cleanup_invoked = shutdown.cleanup_invoked;
                    entry.error = Some(format!("Plugin client runtime failed to start: {error}"));
                }
                return;
            }
        };
        if let Some(entry) = self.entries.get_mut(plugin_id) {
            entry.host = Some(host);
            entry.runtime = Some(runtime);
            entry.bundle_hash = hash;
            entry.last_shutdown_cleanup_invoked = shutdown.cleanup_invoked;
            entry.error = shutdown
                .error
                .map(|error| format!("Previous plugin client cleanup issue: {error}"));
        }
        self.render_entry_panels(plugin_id);
    }

    fn render_all_panels(&mut self) {
        let plugin_ids = self.entries.keys().cloned().collect::<Vec<_>>();
        for plugin_id in plugin_ids {
            self.render_entry_panels(&plugin_id);
        }
    }

    fn render_entry_panels(&mut self, plugin_id: &str) {
        let Some(input) = self.workspace_input.clone() else {
            return;
        };
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        let contributions = runtime
            .contributions()
            .workspace_panels
            .into_iter()
            .filter(|panel| {
                panel.locations.is_empty()
                    || panel
                        .locations
                        .iter()
                        .any(|location| location == "workspace")
            })
            .collect::<Vec<_>>();
        let valid = contributions
            .iter()
            .map(|panel| panel.id.clone())
            .collect::<BTreeSet<_>>();
        entry.panels.retain(|panel_id, _| valid.contains(panel_id));
        entry
            .active_panel_instances
            .retain(|panel_id, _| valid.contains(panel_id));
        for contribution in contributions {
            let panel_id = contribution.id.clone();
            let panel = entry.panels.entry(panel_id.clone()).or_insert_with(|| {
                PluginWorkspacePanelSnapshot {
                    plugin_id: plugin_id.to_owned(),
                    panel_id: panel_id.clone(),
                    workspace_id: input.workspace_id.clone(),
                    title: contribution.title.clone(),
                    tree: None,
                    error: None,
                }
            });
            panel.title = contribution.title.clone();
            let workspace_changed = entry
                .active_panel_instances
                .get(&panel_id)
                .is_none_or(|active| active.workspace_id != input.workspace_id);
            if workspace_changed {
                entry.active_panel_instances.remove(&panel_id);
                panel.tree = None;
                panel.workspace_id = input.workspace_id.clone();
            }
            match runtime.render_workspace_panel(&panel_id, input.clone()) {
                Ok(tree) => {
                    let instance_id = tree.instance_id;
                    panel.tree = Some(tree);
                    panel.error = None;
                    entry.active_panel_instances.insert(
                        panel_id.clone(),
                        ActivePanelInstance {
                            instance_id,
                            workspace_id: input.workspace_id.clone(),
                        },
                    );
                }
                Err(error) => {
                    panel.error = Some(format!("Plugin panel render failed: {error}"));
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
    ) {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        let (active_instance, active_revision) = {
            let Some(active_instance) = entry
                .active_panel_instances
                .get(panel_id)
                .map(|active| active.instance_id)
            else {
                return;
            };
            let Some(panel) = entry.panels.get(panel_id) else {
                return;
            };
            let Some(tree) = panel.tree.as_ref() else {
                return;
            };
            if tree.instance_id != active_instance
                || tree.revision != revision
                || !node_has_handler(&tree.root, handler_id)
            {
                return;
            }
            (active_instance, tree.revision)
        };
        let result = runtime.dispatch_ui_event(active_revision, handler_id);
        if let Some(panel) = entry.panels.get_mut(panel_id) {
            match result {
                Ok(tree) if tree.instance_id == active_instance => {
                    panel.tree = Some(tree);
                    panel.error = None;
                }
                Ok(_) => {}
                Err(error) => {
                    panel.error = Some(format!("Plugin UI event failed: {error}"));
                }
            }
        }
        self.emit_snapshot();
    }

    /// Runs a composer pill's press handler; a failure shows as the plugin's error.
    fn press_composer_pill(&mut self, plugin_id: &str, pill_key: &str) {
        let Some(entry) = self.entries.get_mut(plugin_id) else {
            return;
        };
        let Some(runtime) = entry.runtime.as_ref() else {
            return;
        };
        if let Err(error) = runtime.press_composer_pill(pill_key) {
            entry.error = Some(format!("Plugin composer pill failed: {error}"));
            self.emit_snapshot();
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
            let mut render_contributions = false;
            for event in events {
                match event {
                    PluginUiEvent::ContributionsChanged { .. } => {
                        render_contributions = true;
                        changed = true;
                    }
                    PluginUiEvent::PanelRendered { tree } => {
                        if let Some(entry) = self.entries.get_mut(&plugin_id)
                            && entry
                                .active_panel_instances
                                .get(&tree.panel_id)
                                .is_some_and(|active| active.instance_id == tree.instance_id)
                            && let Some(panel) = entry.panels.get_mut(&tree.panel_id)
                        {
                            panel.tree = Some(tree);
                            panel.error = None;
                            changed = true;
                        }
                    }
                    PluginUiEvent::Diagnostic { .. } => {
                        changed = true;
                    }
                    PluginUiEvent::Console { .. }
                    | PluginUiEvent::OpenPanelRequested { .. }
                    | PluginUiEvent::OpenBrowserRequested { .. } => {}
                }
            }
            if render_contributions {
                self.render_entry_panels(&plugin_id);
                changed = true;
            }
        }
        if changed {
            self.emit_snapshot();
        }
    }

    fn replace_agents(&mut self, agents: Vec<PluginAgent>) {
        if self.agents == agents {
            return;
        }
        self.agents = agents.clone();
        for entry in self.entries.values() {
            if let Some(host) = &entry.host {
                host.update_agents(agents.clone());
            }
        }
    }

    fn mark_desired_error(&mut self, message: String) {
        for plugin_id in self.desired_plugin_ids() {
            let entry = self
                .entries
                .entry(plugin_id)
                .or_insert_with(RuntimeEntry::empty);
            entry.error = Some(message.clone());
        }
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
                    error: entry.error.clone(),
                    last_shutdown_cleanup_invoked: entry.last_shutdown_cleanup_invoked,
                    panels: entry.panels.values().cloned().collect(),
                    diagnostics,
                    command_center_items: contributions.command_center_items,
                    composer_pills: contributions.composer_pills,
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
        for entry in self.entries.values_mut() {
            stop_runtime_entry(entry);
        }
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

fn decode_client_bundle(raw: &str) -> Result<RuntimeModuleGraph, String> {
    let value = serde_json::from_str::<Value>(raw)
        .map_err(|error| format!("Plugin client bundle is not valid JSON: {error}"))?;
    let format = value
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if format != CLIENT_BUNDLE_FORMAT {
        return Err(format!(
            "Unsupported plugin client bundle format {format:?}; expected {CLIENT_BUNDLE_FORMAT:?}"
        ));
    }
    let graph = value
        .get("graph")
        .cloned()
        .ok_or_else(|| "Plugin client bundle does not contain a module graph".to_owned())?;
    serde_json::from_value::<RuntimeModuleGraph>(graph)
        .map_err(|error| format!("Plugin client module graph is invalid: {error}"))
}

#[derive(Default)]
struct RuntimeShutdownOutcome {
    cleanup_invoked: bool,
    error: Option<String>,
}

fn stop_runtime_entry(entry: &mut RuntimeEntry) -> RuntimeShutdownOutcome {
    entry.host = None;
    entry.panels.clear();
    entry.active_panel_instances.clear();
    if let Some(runtime) = entry.runtime.take() {
        shutdown_runtime_bounded(runtime, RUNTIME_SHUTDOWN_TIMEOUT)
    } else {
        RuntimeShutdownOutcome::default()
    }
}

fn shutdown_runtime_bounded(runtime: PluginUiRuntime, timeout: Duration) -> RuntimeShutdownOutcome {
    let (done, done_receiver) = channel();
    let spawned = thread::Builder::new()
        .name("paseo-plugin-ui-shutdown".to_owned())
        .spawn(move || {
            let report = runtime.shutdown();
            let _ = done.send(report);
        });
    if spawned.is_err() {
        return RuntimeShutdownOutcome {
            cleanup_invoked: false,
            error: Some("plugin runtime shutdown thread could not start".to_owned()),
        };
    }
    match done_receiver.recv_timeout(timeout) {
        Ok(Ok(report)) => RuntimeShutdownOutcome {
            cleanup_invoked: report.cleanup_invoked,
            error: report
                .cleanup_error
                .map(|error| format!("plugin cleanup failed: {error}")),
        },
        Ok(Err(error)) => RuntimeShutdownOutcome {
            cleanup_invoked: false,
            error: Some(format!("plugin runtime shutdown failed: {error}")),
        },
        Err(_) => RuntimeShutdownOutcome {
            cleanup_invoked: false,
            error: Some("plugin runtime shutdown timed out".to_owned()),
        },
    }
}

struct DesktopPluginHost {
    plugin_id: String,
    control_commands: tokio_mpsc::Sender<ControlCommand>,
    agents: Arc<Mutex<BTreeMap<String, PluginAgent>>>,
    subscribers: Arc<Mutex<BTreeMap<u64, AgentEventSink>>>,
    cancellations: Arc<Mutex<BTreeMap<u64, Arc<AtomicBool>>>>,
}

impl DesktopPluginHost {
    fn new(plugin_id: String, control_commands: tokio_mpsc::Sender<ControlCommand>) -> Self {
        Self {
            plugin_id,
            control_commands,
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            subscribers: Arc::new(Mutex::new(BTreeMap::new())),
            cancellations: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn replace_agents(&self, agents: Vec<PluginAgent>) {
        let mut current = lock(&self.agents);
        *current = agents
            .into_iter()
            .map(|agent| (agent.id.clone(), agent))
            .collect();
    }

    fn update_agents(&self, agents: Vec<PluginAgent>) {
        let next = agents
            .into_iter()
            .map(|agent| (agent.id.clone(), agent))
            .collect::<BTreeMap<_, _>>();
        let updates = {
            let mut current = lock(&self.agents);
            let mut updates = Vec::new();
            for agent_id in current.keys().cloned().collect::<Vec<_>>() {
                if !next.contains_key(&agent_id) {
                    updates.push(PluginAgentUpdate::Remove { agent_id });
                }
            }
            for (agent_id, agent) in &next {
                if current.get(agent_id) != Some(agent) {
                    updates.push(PluginAgentUpdate::Upsert {
                        agent: agent.clone(),
                    });
                }
            }
            *current = next;
            updates
        };
        if updates.is_empty() {
            return;
        }
        let subscribers = lock(&self.subscribers)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for subscriber in subscribers {
            for update in updates.iter().cloned() {
                subscriber.update(update);
            }
        }
    }
}

impl PluginClientHost for DesktopPluginHost {
    fn invoke_rpc(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<Value, HostCallError>>,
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

    fn cancel_rpc(&self, operation_id: u64) {
        if let Some(cancelled) = lock(&self.cancellations).get(&operation_id) {
            cancelled.store(true, Ordering::SeqCst);
        }
    }

    fn list_agents(
        &self,
        invocation: AgentListInvocation,
        events: AgentEventSink,
        completion: HostCompletion<Result<(), HostCallError>>,
    ) {
        let agents = lock(&self.agents).values().cloned().collect::<Vec<_>>();
        if invocation.subscribe {
            lock(&self.subscribers).insert(invocation.operation_id, events.clone());
        }
        events.snapshot(agents);
        completion.complete(Ok(()));
    }

    fn cancel_agents_list(&self, operation_id: u64) {
        let subscriber = lock(&self.subscribers).remove(&operation_id);
        if let Some(subscriber) = subscriber {
            subscriber.closed(None);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
