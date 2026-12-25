use crate::PluginSchemaShape;
use crate::bundle::ClientPluginBundle;
use crate::host::{
    ComponentInstance, HostStateHandle, PendingOperation, PluginClientHostState, RenderingState,
    create_client_context, install_abort_controller, install_console, install_shallow_equal,
};
use crate::loader::ClientModuleLoader;
use crate::render::neutralize_root;
use crate::types::{
    ComposerSurface, FOCUSED_EVENT, HOVERED_EVENT, HostCallError, NeutralNode, NeutralUiTree,
    PAN_GESTURE_EVENT, PRESSED_EVENT, PanelRenderInput, PluginClientHost, PluginContributions,
    PluginUiDiagnostic, PluginUiDiagnosticKind, PluginUiEvent, SharedPluginState,
    SharedStateHandle, emit_diagnostic, emit_event, lock_shared,
};
use crate::types::{RpcEventSink, RpcOutput, RpcSubscriptionEvent, TimelineRenderInput};
use boa_engine::builtins::promise::PromiseState;
use boa_engine::error::{EngineError, RuntimeLimitError};
use boa_engine::job::JobExecutor;
use boa_engine::object::builtins::{JsFunction, JsPromise};
use boa_engine::object::{IntegrityLevel, JsObject, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsError, JsNativeError, JsString, JsValue, NativeFunction, js_string};
use paseo_plugin_compiler::CompiledPlugin;
use paseo_plugin_runtime::{PluginError, PluginJobExecutor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const PLUGIN_LOOP_ITERATION_LIMIT: u64 = 1_000_000;
pub const PLUGIN_RECURSION_LIMIT: usize = 512;
pub const PLUGIN_STACK_SIZE_LIMIT: usize = 1024 * 10;

/// Result of graceful client-runtime teardown. Cleanup is invoked at most once.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUiShutdownReport {
    pub cleanup_invoked: bool,
    pub cleanup_error: Option<PluginError>,
    pub contributions_removed: bool,
}

pub(crate) enum RenderTarget {
    Timeline(String, Arc<TimelineRenderInput>),
    WorkspacePanel(String),
    Screen {
        screen_id: String,
        params: BTreeMap<String, String>,
    },
    SidebarHeaderItem {
        item_id: String,
    },
    SidebarFooterItem(String),
    SidebarView(String),
    /// What the sidebar item mounted as this instance last passed to `openPopover`.
    SidebarPopover(u64),
    WorkspaceRowBadgeItem(String),
    SettingsScreen(String),
    Composer(ComposerSurface),
    FilePanel(String),
}

const SIDEBAR_POPOVER: &str = "sidebarPopover";

/// Keeps one agent's icon, item and popovers in separate component instances.
fn composer_location(surface: &ComposerSurface) -> String {
    match surface {
        ComposerSurface::Item { agent, .. } => format!("composer-item:{agent}"),
        ComposerSurface::ItemPopover { .. } => "composer-item-popover".to_owned(),
        ComposerSurface::Icon { .. } => "composer-icon".to_owned(),
        ComposerSurface::MenuIcon { path, .. } => {
            format!("composer-menu-icon:{}", serde_json::json!(path))
        }
        ComposerSurface::PillPopover { path, .. } => {
            format!("composer-popover:{}", serde_json::json!(path))
        }
        ComposerSurface::Toolbar { composer, .. } => format!("composer:{composer}"),
        ComposerSurface::NewWorkspace { target, .. } => format!("new-workspace:{target}"),
        ComposerSurface::ChatFooter { agent, .. } => format!("chat-footer:{agent}"),
    }
}

pub(crate) enum WorkerCommand {
    ResolveScreenTitle {
        screen_id: String,
        params: BTreeMap<String, String>,
        respond: Sender<String>,
    },
    RenderTimeline {
        input: Arc<TimelineRenderInput>,
        respond: Sender<Option<NeutralUiTree>>,
    },
    TransformTimeline {
        items: Vec<crate::TimelineTransformInput>,
        respond: Sender<Vec<Option<Vec<crate::TransformedTimelineItem>>>>,
    },
    RenderPanel {
        target: RenderTarget,
        input: Box<PanelRenderInput>,
        respond: Sender<Result<NeutralUiTree, PluginError>>,
    },
    DispatchUiEvent {
        revision: u64,
        handler_id: u64,
        payload: Option<serde_json::Value>,
        respond: Sender<Result<NeutralUiTree, PluginError>>,
    },
    SelectCommandCenterItem {
        item_id: String,
        target: crate::CommandTarget,
        respond: Sender<Result<(), PluginError>>,
    },
    RunAction {
        action: String,
        surfaces: Vec<u64>,
        target: crate::CommandTarget,
        respond: Sender<Result<bool, PluginError>>,
    },
    RunSlashCommand {
        name: String,
        args: String,
        target: crate::CommandTarget,
        respond: Sender<Result<(), PluginError>>,
    },
    OpenNotification(crate::PluginNotificationOpened),
    PressComposerPill {
        pill_key: String,
        path: Vec<String>,
        respond: Sender<Result<(), PluginError>>,
    },
    UnmountPanel(u64),
    CloseFilePanel(u64),
    SettingsChanged(String),
    HtmlFrame(String, crate::HtmlFrameEvent),
    Composers(Arc<crate::PluginComposers>),
    SidebarView(Option<String>),
    Entities(Arc<crate::PluginEntities>),
    SetLocale {
        locale: String,
        respond: Sender<()>,
    },
    SubscriptionEvent {
        operation_id: u64,
        sink: RpcEventSink,
    },
    RpcCompleted {
        operation_id: u64,
        result: Result<RpcOutput, HostCallError>,
    },
    Shutdown {
        respond: Sender<Result<PluginUiShutdownReport, PluginError>>,
    },
}

/// Thread-safe owner handle for one client compatibility runtime.
///
/// Boa contexts, modules, functions, promises, and JSX values are confined to
/// the dedicated worker thread. This handle crosses only owned serializable
/// commands, trees, diagnostics, and events.
pub struct PluginUiRuntime {
    plugin_id: String,
    commands: Sender<WorkerCommand>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shared: SharedStateHandle,
    shutdown_report: Arc<Mutex<Option<PluginUiShutdownReport>>>,
    shutdown_lock: Mutex<()>,
    control_lock: Mutex<()>,
    accepting_control: AtomicBool,
}

impl PluginUiRuntime {
    /// Compile-time client graphs normally enter here. Only the client entry
    /// and its compiler-resolved graph are used; the server graph is untouched.
    pub fn start(
        compiled: &CompiledPlugin,
        host: impl PluginClientHost,
    ) -> Result<Self, PluginError> {
        Self::start_bundle(ClientPluginBundle::from_compiled(compiled)?, host)
    }

    pub fn start_bundle(
        bundle: ClientPluginBundle,
        host: impl PluginClientHost,
    ) -> Result<Self, PluginError> {
        Self::start_bundle_with_host(bundle, Arc::new(host))
    }

    pub fn start_bundle_with_host(
        bundle: ClientPluginBundle,
        host: Arc<dyn PluginClientHost>,
    ) -> Result<Self, PluginError> {
        let plugin_id = bundle.plugin_id.clone();
        let (commands, command_rx) = channel::<WorkerCommand>();
        let (initialize_tx, initialize_rx) = channel::<Result<(), PluginError>>();
        let shared: SharedStateHandle = Arc::new(Mutex::new(SharedPluginState::default()));
        let worker_shared = shared.clone();
        let worker_commands = commands.clone();

        let worker = thread::Builder::new();
        // Nested JS callbacks need more native stack in unoptimized builds.
        #[cfg(debug_assertions)]
        let worker = worker.stack_size(8 * 1024 * 1024);
        let worker = worker
            .name(format!("paseo-plugin-ui-{plugin_id}"))
            .spawn(move || {
                worker_main(
                    bundle,
                    host,
                    command_rx,
                    initialize_tx,
                    worker_commands,
                    worker_shared,
                )
            })
            .map_err(|error| {
                PluginError::transport(format!(
                    "failed to spawn dedicated plugin client runtime thread: {error}"
                ))
            })?;

        let initialized = match initialize_rx.recv() {
            Ok(initialized) => initialized,
            Err(_) => {
                let _ = worker.join();
                return Err(PluginError::transport(
                    "plugin client runtime thread exited before initialization",
                ));
            }
        };
        if let Err(error) = initialized {
            let _ = worker.join();
            return Err(error);
        }

        Ok(Self {
            plugin_id,
            commands,
            worker: Mutex::new(Some(worker)),
            shared,
            shutdown_report: Arc::new(Mutex::new(None)),
            shutdown_lock: Mutex::new(()),
            control_lock: Mutex::new(()),
            accepting_control: AtomicBool::new(true),
        })
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn contributions(&self) -> PluginContributions {
        lock_shared(&self.shared).contributions.clone()
    }

    pub fn diagnostics(&self) -> Vec<PluginUiDiagnostic> {
        lock_shared(&self.shared).diagnostics.clone()
    }

    /// Drains owned events since the previous call. This polling API is
    /// deliberately thread-safe and does not expose any Boa value.
    pub fn drain_events(&self) -> Vec<PluginUiEvent> {
        lock_shared(&self.shared).events.drain(..).collect()
    }

    pub fn render_workspace_panel(
        &self,
        panel_id: &str,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(RenderTarget::WorkspacePanel(panel_id.to_owned()), input)
    }

    /// Settings screens are installation-scoped, independent of any workspace.
    pub fn render_settings_screen(
        &self,
        screen_id: &str,
        mut input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        input.workspace_id.clear();
        input.workspace_name.clear();
        input.location = "settings".into();
        self.render_component(RenderTarget::SettingsScreen(screen_id.to_owned()), input)
    }

    pub fn render_screen(
        &self,
        screen_id: &str,
        params: BTreeMap<String, String>,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(
            RenderTarget::Screen {
                screen_id: screen_id.into(),
                params,
            },
            input,
        )
    }

    pub fn render_sidebar_header_item(
        &self,
        item_id: &str,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(
            RenderTarget::SidebarHeaderItem {
                item_id: item_id.into(),
            },
            input,
        )
    }

    pub fn render_sidebar_footer_item(
        &self,
        item_id: &str,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(RenderTarget::SidebarFooterItem(item_id.to_owned()), input)
    }

    /// A view in place of the workspace list. `input` names the workspace and agent on screen.
    pub fn render_sidebar_view(
        &self,
        view_id: &str,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(RenderTarget::SidebarView(view_id.to_owned()), input)
    }

    /// The popover that the sidebar item mounted as `item` opened.
    pub fn render_sidebar_popover(
        &self,
        item: u64,
        mut input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        input.location = SIDEBAR_POPOVER.into();
        self.render_component(RenderTarget::SidebarPopover(item), input)
    }

    /// One instance per workspace: `input.workspace_id` names the row the item is drawn on.
    pub fn render_workspace_row_badge_item(
        &self,
        item_id: &str,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        self.render_component(
            RenderTarget::WorkspaceRowBadgeItem(item_id.to_owned()),
            input,
        )
    }

    /// One instance per agent: `input` names the workspace and agent whose composer shows it.
    pub fn render_composer_surface(
        &self,
        surface: &ComposerSurface,
        mut input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        input.location = composer_location(surface);
        self.render_component(RenderTarget::Composer(surface.clone()), input)
    }

    /// One instance per tab: `input.file` names the tab and its file.
    pub fn render_file_panel(
        &self,
        panel_id: &str,
        mut input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        input.location = "file".into();
        self.render_component(RenderTarget::FilePanel(panel_id.to_owned()), input)
    }

    /// Unmounts a file panel whose tab was closed: unlike one that another panel replaces with
    /// [`Self::unmount_workspace_panel`], it writes nothing any more.
    pub fn close_file_panel(&self, instance_id: u64) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::CloseFilePanel(instance_id))
    }

    pub fn unmount_screen(&self, instance_id: u64) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::UnmountPanel(instance_id))
    }

    pub fn unmount_sidebar_item(&self, instance_id: u64) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::UnmountPanel(instance_id))
    }

    /// Falls back to the screen ID for missing, throwing or empty titles.
    pub fn resolve_screen_title(
        &self,
        screen_id: &str,
        params: BTreeMap<String, String>,
    ) -> Result<String, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::ResolveScreenTitle {
            screen_id: screen_id.into(),
            params,
            respond,
        })?;
        response
            .recv()
            .map_err(|_| PluginError::transport("plugin runtime stopped during title resolution"))
    }

    /// Missing renderers, schema failures and component errors use the host fallback.
    pub fn render_timeline_item(
        &self,
        input: TimelineRenderInput,
    ) -> Result<Option<NeutralUiTree>, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::RenderTimeline {
            input: Arc::new(input),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during timeline rendering")
        })
    }

    /// What the plugin draws in place of each item: `None` leaves the item as it is, and no items
    /// hide it. A transformer that fails is skipped, with a line in the plugin's log.
    pub fn transform_timeline(
        &self,
        items: Vec<crate::TimelineTransformInput>,
    ) -> Result<Vec<Option<Vec<crate::TransformedTimelineItem>>>, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::TransformTimeline { items, respond })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped while it transformed a timeline")
        })
    }

    fn render_component(
        &self,
        target: RenderTarget,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::RenderPanel {
            target,
            input: Box::new(input),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during panel rendering")
        })?
    }

    /// Retire a mounted panel, settings screen or timeline item and its subscriptions.
    pub fn unmount_workspace_panel(&self, instance_id: u64) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::UnmountPanel(instance_id))
    }

    /// Dispatches a UI event handler from a specific render revision. An unchanged
    /// control also accepts the immediately preceding revision.
    pub fn dispatch_ui_event(
        &self,
        revision: u64,
        handler_id: u64,
    ) -> Result<NeutralUiTree, PluginError> {
        self.dispatch_ui_event_with_payload(revision, handler_id, None)
    }

    /// Dispatches a UI event with an optional JSON argument (for example a text input's
    /// `onChangeText` value or a select's `onValueChange` option).
    pub fn dispatch_ui_event_with_payload(
        &self,
        revision: u64,
        handler_id: u64,
        payload: Option<serde_json::Value>,
    ) -> Result<NeutralUiTree, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::DispatchUiEvent {
            revision,
            handler_id,
            payload,
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during UI event dispatch")
        })?
    }

    /// The daemon reported `plugin_settings_changed` for this plugin's `settings_id`: every
    /// mounted `useSettings(settings_id)` hook reads its settings again, like upstream
    /// invalidating `pluginSettingsKey(settingsId)`. Re-rendered trees arrive as
    /// `PluginUiEvent::PanelRendered`.
    pub fn notify_settings_changed(&self, settings_id: &str) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::SettingsChanged(settings_id.to_owned()))
    }

    /// Tells the `HtmlFrame` that calls itself `frame` what became of its page.
    pub fn html_frame_event(
        &self,
        frame: String,
        event: crate::HtmlFrameEvent,
    ) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::HtmlFrame(frame, event))
    }

    /// Publishes what `useWorkspaces`, `useAgents` and `useProjects` read. Components that read
    /// it render again; their trees arrive as `PluginUiEvent::PanelRendered`.
    pub fn set_entities(&self, entities: Arc<crate::PluginEntities>) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::Entities(entities))
    }

    /// What the sidebar shows, for `client.sidebarView`: `<plugin>/<view>`, or the workspace list.
    pub fn set_sidebar_view(&self, selection: Option<&str>) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::SidebarView(selection.map(str::to_owned)))
    }

    /// Publishes the composers the plugin reaches. Components that read them render again, like
    /// those of [`Self::set_entities`].
    pub fn set_composers(&self, composers: Arc<crate::PluginComposers>) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::Composers(composers))
    }

    /// The app's language changed: labels, dates and `useTranslation` follow it. Mounted
    /// components show it when they render again.
    pub fn set_locale(&self, locale: &str) -> Result<(), PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::SetLocale {
            locale: locale.to_owned(),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during a language change")
        })
    }

    /// Selects an item that has an `onSelect`; [`Self::run_action`] runs one that names an action.
    pub fn select_command_center_item(
        &self,
        item_id: &str,
        target: &crate::CommandTarget,
    ) -> Result<(), PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::SelectCommandCenterItem {
            item_id: item_id.to_owned(),
            target: target.clone(),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during command selection")
        })?
    }

    /// Runs an action: the handlers of the mounted components `surfaces` names, in that order,
    /// then the action's own `run`, until one does not decline.
    pub fn run_action(
        &self,
        action: &str,
        surfaces: &[u64],
        target: &crate::CommandTarget,
    ) -> Result<bool, PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::RunAction {
            action: action.to_owned(),
            surfaces: surfaces.to_vec(),
            target: target.clone(),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped while an action ran")
        })?
    }

    /// Runs `/name args`. What it throws or rejects with also becomes a
    /// [`PluginUiEvent::ComposerPillFailed`].
    pub fn run_slash_command(
        &self,
        name: &str,
        args: &str,
        target: &crate::CommandTarget,
    ) -> Result<(), PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::RunSlashCommand {
            name: name.to_owned(),
            args: args.to_owned(),
            target: target.clone(),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped while a slash command ran")
        })?
    }

    /// Runs the `onNotificationOpen` handlers; a [`PluginUiEvent::NotificationOpened`] follows.
    pub fn open_notification(
        &self,
        opened: crate::PluginNotificationOpened,
    ) -> Result<(), PluginError> {
        self.send_control(WorkerCommand::OpenNotification(opened))
    }

    pub fn press_composer_pill(&self, pill_key: &str) -> Result<(), PluginError> {
        self.press_composer_pill_item(pill_key, &[])
    }

    /// Runs the action of the menu item at `path`, or of the pill itself when it is empty. A
    /// hidden, disabled or pending target ignores the press, as in upstream.
    pub fn press_composer_pill_item(
        &self,
        pill_key: &str,
        path: &[String],
    ) -> Result<(), PluginError> {
        let (respond, response) = channel();
        self.send_control(WorkerCommand::PressComposerPill {
            pill_key: pill_key.to_owned(),
            path: path.to_vec(),
            respond,
        })?;
        response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during composer pill press")
        })?
    }

    fn send_control(&self, command: WorkerCommand) -> Result<(), PluginError> {
        let _control = self
            .control_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.accepting_control.load(Ordering::SeqCst) {
            return Err(PluginError::transport("plugin client runtime is stopping"));
        }
        self.commands
            .send(command)
            .map_err(|_| PluginError::transport("plugin client runtime is stopped"))
    }

    pub fn shutdown(&self) -> Result<PluginUiShutdownReport, PluginError> {
        let _guard = self
            .shutdown_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(report) = self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(report);
        }

        let (respond, response) = channel();
        {
            let _control = self
                .control_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.accepting_control.store(false, Ordering::SeqCst);
            self.commands
                .send(WorkerCommand::Shutdown { respond })
                .map_err(|_| PluginError::transport("plugin client runtime is already stopped"))?;
        }
        let report = response.recv().map_err(|_| {
            PluginError::transport("plugin client runtime stopped during shutdown")
        })??;
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = worker.join();
        }
        *self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(report.clone());
        Ok(report)
    }
}

impl std::fmt::Debug for PluginUiRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiRuntime")
            .field("plugin_id", &self.plugin_id)
            .finish_non_exhaustive()
    }
}

impl Drop for PluginUiRuntime {
    fn drop(&mut self) {
        if self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none()
        {
            let (respond, response) = channel();
            let sent = {
                let _control = self
                    .control_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.accepting_control.store(false, Ordering::SeqCst);
                self.commands
                    .send(WorkerCommand::Shutdown { respond })
                    .is_ok()
            };
            if sent {
                let _ = response.recv();
            }
        }
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = worker.join();
        }
    }
}

fn worker_main(
    bundle: ClientPluginBundle,
    host: Arc<dyn PluginClientHost>,
    commands: Receiver<WorkerCommand>,
    initialize: Sender<Result<(), PluginError>>,
    command_sender: Sender<WorkerCommand>,
    shared: SharedStateHandle,
) {
    let mut worker = match ClientWorker::new(bundle, host, command_sender, shared) {
        Ok(worker) => worker,
        Err(error) => {
            let _ = initialize.send(Err(error));
            return;
        }
    };
    if initialize.send(Ok(())).is_err() {
        return;
    }

    loop {
        let next_delay = worker.timers.borrow().next_delay();
        let command = match next_delay {
            Some(delay) => match commands.recv_timeout(delay) {
                Ok(command) => command,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(error) = crate::timers::fire_next(
                        &worker.timers,
                        &mut worker.context,
                        &worker.executor,
                    ) {
                        record_error(&worker.state, PluginUiDiagnosticKind::Job, "timer", &error);
                    }
                    worker.render_dirty_instances(false);
                    worker.run_pending_cleanups();
                    continue;
                }
                Err(_) => break,
            },
            None => match commands.recv() {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        match command {
            WorkerCommand::ResolveScreenTitle {
                screen_id,
                params,
                respond,
            } => {
                let title = worker.screen_title(&screen_id, params).unwrap_or(screen_id);
                let _ = respond.send(title);
            }
            WorkerCommand::RenderTimeline { input, respond } => {
                let key = format!("{}/{}", input.kind, input.version);
                let panel = PanelRenderInput {
                    host_id: input.host_id.clone(),
                    host_label: input.host_label.clone(),
                    theme: input.theme.clone(),
                    layout: input.layout,
                    location: "timeline".into(),
                    browser_available: false,
                    ..PanelRenderInput::new("", "")
                };
                let target = RenderTarget::Timeline(key, input);
                let _ = respond.send(worker.render_panel_inner(&target, panel).ok());
            }
            WorkerCommand::TransformTimeline { items, respond } => {
                let _ = respond.send(worker.transform_timeline(&items));
            }
            WorkerCommand::RenderPanel {
                target,
                input,
                respond,
            } => {
                let _ = respond.send(worker.render_panel(&target, *input));
            }
            WorkerCommand::DispatchUiEvent {
                revision,
                handler_id,
                payload,
                respond,
            } => {
                let _ = respond.send(worker.dispatch_ui_event(revision, handler_id, payload));
            }
            WorkerCommand::SelectCommandCenterItem {
                item_id,
                target,
                respond,
            } => {
                let _ = respond.send(worker.select_command_center_item(&item_id, &target));
            }
            WorkerCommand::RunAction {
                action,
                surfaces,
                target,
                respond,
            } => {
                let _ = respond.send(worker.run_action(&action, &surfaces, &target));
            }
            WorkerCommand::RunSlashCommand {
                name,
                args,
                target,
                respond,
            } => {
                let _ = respond.send(worker.run_slash_command(&name, &args, &target));
            }
            WorkerCommand::OpenNotification(opened) => worker.open_notification(&opened),
            WorkerCommand::PressComposerPill {
                pill_key,
                path,
                respond,
            } => {
                let _ = respond.send(worker.press_composer_pill(&pill_key, &path));
            }
            WorkerCommand::UnmountPanel(id) => {
                worker.state.0.borrow_mut().unmount_instance(id);
            }
            WorkerCommand::CloseFilePanel(id) => {
                let mut state = worker.state.0.borrow_mut();
                state.closed_file_tabs.insert(id);
                state.unmount_instance(id);
            }
            WorkerCommand::SettingsChanged(id) => {
                worker.state.0.borrow_mut().settings_changed(&id);
                worker.render_dirty_instances(false);
            }
            WorkerCommand::HtmlFrame(frame, event) => worker.html_frame_event(&frame, event),
            WorkerCommand::Entities(entities) => {
                worker.set_entities(entities);
            }
            WorkerCommand::SidebarView(selection) => {
                worker.set_sidebar_view(selection.as_deref());
            }
            WorkerCommand::Composers(composers) => {
                worker.state.0.borrow_mut().set_composers(composers);
                worker.render_dirty_instances(false);
            }
            WorkerCommand::SetLocale { locale, respond } => {
                worker.state.0.borrow_mut().locale.clone_from(&locale);
                let shown = install_locale(&mut worker.context, &locale)
                    .and_then(|()| crate::host::relabel_contributions(&mut worker.context));
                if let Err(error) = shown {
                    let error = PluginError::invalid_bundle(error.to_string());
                    record_error(
                        &worker.state,
                        PluginUiDiagnosticKind::Job,
                        "language change",
                        &error,
                    );
                }
                let _ = respond.send(());
            }
            WorkerCommand::SubscriptionEvent { operation_id, sink } => {
                if let Some(event) = sink.dequeue() {
                    worker.subscription_event(operation_id, event);
                }
            }
            WorkerCommand::RpcCompleted {
                operation_id,
                result,
            } => worker.complete_rpc(operation_id, result),
            WorkerCommand::Shutdown { respond } => {
                worker.timers.borrow_mut().clear();
                let _ = respond.send(worker.shutdown());
                break;
            }
        }
        worker.run_pending_cleanups();
    }
}

struct ClientWorker {
    context: Context,
    executor: Rc<PluginJobExecutor>,
    state: HostStateHandle,
    timers: crate::timers::Timers,
}

/// Makes dates and numbers read as `locale` writes them, and gives plugins `Intl`.
pub(crate) fn install_locale(context: &mut Context, locale: &str) -> boa_engine::JsResult<()> {
    let install = context.eval(boa_engine::Source::from_bytes(include_str!("locale.js")))?;
    let install = install.as_callable().expect("locale.js is a function");
    let locale = boa_engine::JsString::from(locale);
    let dates = install.call(&JsValue::undefined(), &[locale.into()], context)?;
    let install = context.eval(boa_engine::Source::from_bytes(include_str!("intl.js")))?;
    let install = install.as_callable().expect("intl.js is a function");
    let formats = crate::translations::native_formats(context);
    install.call(&JsValue::undefined(), &[dates, formats.into()], context)?;
    Ok(())
}

/// npm packages ask React Native's `process` whether they are being developed.
fn install_process(context: &mut Context) -> boa_engine::JsResult<()> {
    context.eval(boa_engine::Source::from_bytes(
        r#"globalThis.process ??= { env: { NODE_ENV: "production" } };"#,
    ))?;
    Ok(())
}

enum DispatchError {
    Unrecorded(PluginError),
    Recorded(PluginError),
}

impl From<PluginError> for DispatchError {
    fn from(error: PluginError) -> Self {
        Self::Unrecorded(error)
    }
}

impl ClientWorker {
    fn new(
        bundle: ClientPluginBundle,
        host: Arc<dyn PluginClientHost>,
        command_sender: Sender<WorkerCommand>,
        shared: SharedStateHandle,
    ) -> Result<Self, PluginError> {
        let entry_key = bundle.client.entry.clone();
        let plugin_id = bundle.plugin_id.clone();
        // `useComposers`, or `composers` of a command: both names survive minification.
        let mut modules = bundle.client.modules.values();
        let reads_composers = modules.any(|module| module.source.contains("omposers"));
        let loader = Rc::new(ClientModuleLoader::new(bundle.client));
        let executor = Rc::new(PluginJobExecutor::new());
        let mut context = Context::builder()
            .module_loader(loader.clone())
            .job_executor(executor.clone())
            .build()
            .map_err(|error| {
                PluginError::invalid_bundle(format!("failed to initialize Boa context: {error}"))
            })?;
        {
            let limits = context.runtime_limits_mut();
            limits.set_loop_iteration_limit(PLUGIN_LOOP_ITERATION_LIMIT);
            limits.set_recursion_limit(PLUGIN_RECURSION_LIMIT);
            limits.set_stack_size_limit(PLUGIN_STACK_SIZE_LIMIT);
        }
        let shallow_equal = install_shallow_equal(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!(
                "failed to install shallow equality comparator: {error}"
            ))
        })?;
        let state = HostStateHandle(Rc::new(std::cell::RefCell::new(
            PluginClientHostState::new(host, command_sender, shared, shallow_equal),
        )));
        state.0.borrow_mut().reads_composers = reads_composers;
        state.0.borrow_mut().plugin_id = plugin_id;
        context.insert_data(state.clone());
        let timers = crate::timers::install(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install timers: {error}"))
        })?;
        crate::host::install_window(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install window.open: {error}"))
        })?;
        let locale = state.0.borrow().locale.clone();
        install_process(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("client worker process: {error}"))
        })?;
        install_locale(&mut context, &locale).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install date formatting: {error}"))
        })?;
        install_console(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install plugin console: {error}"))
        })?;
        install_abort_controller(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install AbortController: {error}"))
        })?;

        let result = (|| {
            let module =
                loader
                    .parse_entry(&mut context)
                    .map_err(|error| PluginError::ModuleParse {
                        module: entry_key.clone(),
                        message: error.to_string(),
                    })?;
            load_link_evaluate(&module, &entry_key, &mut context, &executor)?;
            initialize_contribution(&module, &entry_key, &mut context, &executor, &state)
        })();
        if let Err(error) = result {
            state.0.borrow_mut().active = false;
            cancel_pending_operations(&state, &mut context);
            state.0.borrow_mut().rollback_contributions();
            record_error(
                &state,
                PluginUiDiagnosticKind::Evaluation,
                "client initialization",
                &error,
            );
            return Err(error);
        }

        Ok(Self {
            context,
            executor,
            state,
            timers,
        })
    }

    fn screen_title(&mut self, id: &str, params: BTreeMap<String, String>) -> Option<String> {
        let source = {
            let state = self.state.0.borrow();
            let screen = state.screens.values().find(|s| s.metadata.id == id)?;
            if let Some(title) = &screen.metadata.title {
                return Some(title.clone());
            }
            state
                .registrations
                .get(&screen.registration_id)?
                .source
                .clone()
        };
        let title = source
            .get(js_string!("title"), &mut self.context)
            .ok()?
            .as_callable()?;
        let params = JsValue::from_json(&serde_json::json!(params), &mut self.context).ok()?;
        let result = title
            .call(&JsValue::undefined(), &[params], &mut self.context)
            .ok()?;
        // Upstream resolves the function's `PluginText` result like a static title.
        crate::host::plugin_text(&result, &mut self.context)
            .ok()
            .flatten()
    }

    fn render_panel(
        &mut self,
        target: &RenderTarget,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        let result = self.render_panel_inner(target, input);
        if let Err(error) = &result {
            record_error(
                &self.state,
                PluginUiDiagnosticKind::Render,
                "workspace panel render",
                error,
            );
        }
        result
    }

    fn render_panel_inner(
        &mut self,
        target: &RenderTarget,
        input: PanelRenderInput,
    ) -> Result<NeutralUiTree, PluginError> {
        let mut input = input;
        let surface = matches!(
            target,
            RenderTarget::Screen { .. }
                | RenderTarget::SidebarHeaderItem { .. }
                | RenderTarget::SidebarFooterItem(_)
                | RenderTarget::SidebarView(_)
        );
        let (panel_id, registration_id, component, timeline, existing) = {
            let state = self.state.0.borrow();
            let (panel_id, registration_id, component, timeline) = match target {
                RenderTarget::Composer(surface) => {
                    let (registration_id, component) = composer_component(&state, surface, &input)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unavailable composer surface {surface:?}"),
                        })?;
                    (
                        format!("{}:{registration_id}", input.location),
                        registration_id,
                        component,
                        None,
                    )
                }
                RenderTarget::Timeline(key, item) => {
                    let renderer = state.timeline_renderers.get(key).ok_or_else(|| {
                        PluginError::ContributionValidation {
                            message: format!("unknown timeline renderer {key:?}"),
                        }
                    })?;
                    (
                        format!("timeline:{key}:{}", item.item_id),
                        renderer.registration_id,
                        renderer.component.clone(),
                        Some((item.clone(), renderer.schema.clone())),
                    )
                }
                RenderTarget::WorkspacePanel(id) => {
                    let panel = state.workspace_panels.get(id).ok_or_else(|| {
                        PluginError::ContributionValidation {
                            message: format!("unknown workspace panel {id:?}"),
                        }
                    })?;
                    if (panel.metadata.context == "agent") != input.agent_id.is_some() {
                        return Err(PluginError::ContributionValidation {
                            message: format!("Plugin panel context is unavailable: {id:?}"),
                        });
                    }
                    (
                        id.clone(),
                        panel.registration_id,
                        panel.component.clone(),
                        None,
                    )
                }
                RenderTarget::Screen { screen_id, params } => {
                    let screen = state
                        .screens
                        .values()
                        .find(|s| s.metadata.id == *screen_id)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown screen {screen_id:?}"),
                        })?;
                    input.current_screen = Some((screen_id.clone(), params.clone()));
                    (
                        screen_id.clone(),
                        screen.registration_id,
                        screen.component.clone(),
                        None,
                    )
                }
                RenderTarget::SidebarHeaderItem { item_id } => {
                    let item = state
                        .sidebar_header_items
                        .values()
                        .find(|s| s.metadata.id == *item_id)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown sidebar header item {item_id:?}"),
                        })?;
                    (
                        item_id.clone(),
                        item.registration_id,
                        item.component.clone(),
                        None,
                    )
                }
                RenderTarget::SidebarFooterItem(id) => {
                    let item = state
                        .sidebar_footer_items
                        .values()
                        .find(|item| item.metadata.id == *id)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown sidebar footer item {id:?}"),
                        })?;
                    (
                        id.clone(),
                        item.registration_id,
                        item.component.clone(),
                        None,
                    )
                }
                RenderTarget::SidebarView(id) => {
                    let mut views = state.sidebar_views.values();
                    let view = views.find(|view| view.metadata.id == *id).ok_or_else(|| {
                        PluginError::ContributionValidation {
                            message: format!("unknown sidebar view {id:?}"),
                        }
                    })?;
                    (
                        // A screen may have the same id, and its text fields are not the view's.
                        format!("view:{id}"),
                        view.registration_id,
                        view.component.clone(),
                        None,
                    )
                }
                RenderTarget::SidebarPopover(item) => {
                    let owner = state.instances.get(item);
                    let content = state.item_popovers.get(item);
                    let (owner, content) =
                        owner
                            .zip(content)
                            .ok_or_else(|| PluginError::ContributionValidation {
                                message: "the sidebar item has no popover".into(),
                            })?;
                    (
                        // Its handlers and text fields are not the item's own, and the header and
                        // the footer may use the same item id.
                        format!("popover:{}:{}", owner.input.location, owner.panel_id),
                        owner.registration_id,
                        content.clone(),
                        None,
                    )
                }
                RenderTarget::WorkspaceRowBadgeItem(id) => {
                    let item = state
                        .workspace_row_badge_items
                        .values()
                        .find(|item| item.metadata.id == *id)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown workspace row badge item {id:?}"),
                        })?;
                    (
                        id.clone(),
                        item.registration_id,
                        item.component.clone(),
                        None,
                    )
                }
                RenderTarget::FilePanel(id) => {
                    let mut panels = state.file_panels.values();
                    let panel = panels
                        .find(|panel| panel.metadata.id == *id && input.file.is_some())
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown file panel {id:?}"),
                        })?;
                    // Input text and events are addressed by this ID, so tabs do not share one.
                    let tab = file_tab(&input).unwrap_or_default();
                    (
                        format!("file:{id}:{tab}"),
                        panel.registration_id,
                        panel.component.clone(),
                        None,
                    )
                }
                RenderTarget::SettingsScreen(id) => {
                    let screen = state
                        .settings_screens
                        .values()
                        .find(|screen| screen.metadata.id == *id)
                        .ok_or_else(|| PluginError::ContributionValidation {
                            message: format!("unknown settings screen {id:?}"),
                        })?;
                    (
                        id.clone(),
                        screen.registration_id,
                        screen.component.clone(),
                        None,
                    )
                }
            };
            let existing = state
                .instances
                .values()
                .find(|instance| {
                    instance.registration_id == registration_id
                        && (surface && instance.input.location != SIDEBAR_POPOVER
                            || (instance.input.workspace_id == input.workspace_id
                                && instance.input.agent_id == input.agent_id
                                && instance.input.location == input.location
                                && file_tab(&instance.input) == file_tab(&input)))
                        && timeline.as_ref().is_none_or(|(item, _)| {
                            instance.timeline.as_ref().is_some_and(|(old, _)| {
                                old.item_id == item.item_id && old.agent_id == item.agent_id
                            })
                        })
                })
                .map(|instance| instance.id);
            (panel_id, registration_id, component, timeline, existing)
        };
        let composer = match target {
            RenderTarget::Composer(surface) => Some(surface.clone()),
            _ => None,
        };
        // Another Content in the same popover is another component: its hooks start over.
        let existing = existing.filter(|id| {
            let mut state = self.state.0.borrow_mut();
            let popover = composer.is_some() || matches!(target, RenderTarget::SidebarPopover(_));
            let same = !popover || JsObject::equals(&state.instances[id].component, &component);
            if !same {
                state.unmount_instance(*id);
            }
            same
        });
        let instance_id = if let Some(instance_id) = existing {
            let mut state = self.state.0.borrow_mut();
            if let Some(instance) = state.instances.get_mut(&instance_id) {
                instance.timeline = timeline;
                instance.input = input;
                instance.component = component;
            }
            instance_id
        } else {
            let mut state = self.state.0.borrow_mut();
            let instance_id = state.allocate_instance_id();
            state.instances.insert(
                instance_id,
                ComponentInstance {
                    id: instance_id,
                    registration_id,
                    panel_id,
                    timeline,
                    composer,
                    component,
                    input,
                    revision: 0,
                    retained_handlers: Default::default(),
                    event_handlers: BTreeMap::new(),
                    last_tree: None,
                    shortcuts: Default::default(),
                },
            );
            instance_id
        };
        let mut result = self.render_instance(instance_id, false);
        // An async device migration can settle during the render's job pump.
        // Publish its result without waiting for an unrelated UI event.
        for _ in 0..NESTED_UPDATE_LIMIT {
            if result.is_err()
                || !self
                    .state
                    .0
                    .borrow_mut()
                    .dirty_instances
                    .remove(&instance_id)
            {
                break;
            }
            result = self.render_instance(instance_id, false);
        }
        // Failed first renders and timeline fallbacks leave the host without a tree.
        if result.is_err() && (existing.is_none() || matches!(target, RenderTarget::Timeline(..))) {
            self.state.0.borrow_mut().unmount_instance(instance_id);
        }
        result
    }

    fn render_instance(
        &mut self,
        instance_id: u64,
        subscription: bool,
    ) -> Result<NeutralUiTree, PluginError> {
        let (component, input, panel_id, hook_snapshot, timeline, composer) = {
            let mut state = self.state.0.borrow_mut();
            let (component, revision_input, panel_id, timeline, composer) = {
                let Some(instance) = state.instances.get_mut(&instance_id) else {
                    return Err(PluginError::job(
                        "workspace panel render",
                        format!("component instance {instance_id} is unavailable"),
                    ));
                };
                (
                    instance.component.clone(),
                    instance.input.clone(),
                    instance.panel_id.clone(),
                    instance.timeline.clone(),
                    instance.composer.clone(),
                )
            };
            let hook_snapshot: BTreeMap<String, Vec<crate::host::HookSlot>> = state
                .hooks
                .iter()
                .filter(|((id, _), _)| *id == instance_id)
                .map(|((_, scope), slots)| (scope.clone(), slots.clone()))
                .collect();
            state.forget_entity_reads(instance_id);
            state.rendering = Some(RenderingState {
                instance_id,
                scope: String::new(),
                hook_cursor: 0,
                used_hooks: BTreeMap::new(),
                input: revision_input.clone(),
                context_stack: Vec::new(),
                shortcuts: Default::default(),
                pressables: Default::default(),
            });
            (
                component,
                revision_input,
                panel_id,
                hook_snapshot,
                timeline,
                composer,
            )
        };

        let kind = {
            let state = self.state.0.borrow();
            state
                .registrations
                .get(&state.instances[&instance_id].registration_id)
                .map(|r| r.kind)
        };
        let composer = composer.map(|surface| (instance_id, surface));
        let context = &mut self.context;
        let props = create_panel_props(&input, instance_id, timeline, kind, composer, context);
        let props = props.and_then(|props| {
            if let Some(file) = &input.file {
                crate::file_panel::extend_props(&props, file, instance_id, context)?;
            }
            Ok(props)
        });
        let call_result = props.and_then(|props| {
            component.call(&JsValue::undefined(), &[props.into()], &mut self.context)
        });

        let mut event_handlers = BTreeMap::new();
        let render_result = (|| {
            let value = call_result.map_err(|error| {
                js_error_as_plugin("workspace panel render", &error, |message| {
                    PluginError::job("workspace panel render", message)
                })
            })?;
            pump_jobs(&mut self.context, &self.executor, "workspace panel render")?;
            neutralize_root(value, instance_id, &mut self.context, &mut event_handlers).map_err(
                |error| {
                    js_error_as_plugin("neutral UI conversion", &error, |message| {
                        PluginError::job("neutral UI conversion", message)
                    })
                },
            )
        })();
        let (used_hooks, mut shortcuts, pressables) = {
            let mut state = self.state.0.borrow_mut();
            state
                .rendering
                .take()
                .map(|rendering| {
                    let RenderingState {
                        used_hooks,
                        shortcuts,
                        pressables,
                        ..
                    } = rendering;
                    (used_hooks, shortcuts, pressables)
                })
                .unwrap_or_default()
        };
        shortcuts.settle();
        let mut root = match render_result {
            Ok(root) => root,
            Err(error) => {
                let mut state = self.state.0.borrow_mut();
                let scopes: Vec<_> = state
                    .hooks
                    .keys()
                    .filter(|(id, _)| *id == instance_id)
                    .cloned()
                    .collect();
                for key in scopes {
                    if let Some(slots) = state.hooks.remove(&key) {
                        crate::host::cancel_removed_subscriptions(&slots, &[], &mut state);
                    }
                }
                for (scope, slots) in hook_snapshot {
                    state.hooks.insert((instance_id, scope), slots);
                }
                return Err(error);
            }
        };

        let (tree, unchanged) = {
            let mut state = self.state.0.borrow_mut();
            state
                .press_states
                .retain(|(id, path), _| *id != instance_id || pressables.contains(path));
            state
                .long_presses
                .retain(|(id, path), _| *id != instance_id || pressables.contains(path));
            let Some(instance) = state.instances.get_mut(&instance_id) else {
                return Err(PluginError::job(
                    "workspace panel render",
                    format!("component instance {instance_id} is unavailable"),
                ));
            };
            if let Some(previous) = &instance.last_tree {
                retain_control_ids(&previous.root, &mut root, &mut event_handlers);
            }
            let surface = shortcuts.surface();
            instance.shortcuts = shortcuts;
            let unchanged = subscription
                && instance
                    .last_tree
                    .as_ref()
                    .is_some_and(|old| old.root == root && old.shortcuts == surface);
            let same_controls = subscription
                && !event_handlers.is_empty()
                && event_handlers.keys().eq(instance.event_handlers.keys());
            // The desktop checks the event revision before forwarding a press.
            // Streaming text alone must not retire a still-displayed set of controls.
            let revision = if unchanged || same_controls {
                instance.revision
            } else {
                instance.retained_handlers = event_handlers
                    .keys()
                    .filter(|id| instance.event_handlers.contains_key(id))
                    .copied()
                    .collect();
                instance.revision + 1
            };
            let tree = NeutralUiTree {
                panel_id,
                instance_id,
                revision,
                root,
                shortcuts: surface,
            };
            let published_tree = tree.clone();
            instance.revision = revision;
            instance.event_handlers = event_handlers;
            instance.last_tree = Some(published_tree);

            // Truncate hooks after conditional branches and drop scopes that
            // unmounted during this render.
            let scopes: Vec<_> = state
                .hooks
                .keys()
                .filter(|(id, _)| *id == instance_id)
                .cloned()
                .collect();
            for key in scopes {
                let scope = key.1.clone();
                if let Some(used) = used_hooks.get(&scope) {
                    if let Some(slots) = state.hooks.get_mut(&key) {
                        slots.truncate(*used);
                    }
                } else if let Some(slots) = state.hooks.remove(&key) {
                    state.drop_hooks(slots);
                }
            }
            for (scope, old_slots) in &hook_snapshot {
                let new_slots = state.hooks.get(&(instance_id, scope.clone())).cloned();
                if let Some(new_slots) = new_slots {
                    crate::host::cancel_removed_subscriptions(old_slots, &new_slots, &mut state);
                }
            }
            (tree, unchanged)
        };

        self.run_pending_effects(instance_id)?;
        if unchanged {
            return Ok(tree);
        }
        let shared = self.state.0.borrow().shared.clone();
        emit_event(&shared, PluginUiEvent::PanelRendered { tree: tree.clone() });
        Ok(tree)
    }

    /// Runs the effect cleanups of components that unmounted. They can set state or unmount more.
    fn run_pending_cleanups(&mut self) {
        loop {
            let cleanups = std::mem::take(&mut self.state.0.borrow_mut().pending_cleanups);
            if cleanups.is_empty() {
                self.state.0.borrow_mut().settle_terminals();
                return;
            }
            for cleanup in cleanups {
                let _ = cleanup.call(&JsValue::undefined(), &[], &mut self.context);
            }
            if let Err(error) = pump_jobs(&mut self.context, &self.executor, "useEffect cleanup") {
                record_error(
                    &self.state,
                    PluginUiDiagnosticKind::Job,
                    "useEffect cleanup",
                    &error,
                );
            }
            self.render_dirty_instances(false);
        }
    }

    fn run_pending_effects(&mut self, instance_id: u64) -> Result<(), PluginError> {
        loop {
            let pending: Vec<(String, usize, JsFunction, Option<JsFunction>)> = {
                let mut state = self.state.0.borrow_mut();
                let mut pending = Vec::new();
                for ((id, scope), slots) in state.hooks.iter_mut() {
                    if *id != instance_id {
                        continue;
                    }
                    for (index, slot) in slots.iter_mut().enumerate() {
                        if let crate::host::HookSlot::Effect {
                            create,
                            cleanup,
                            pending: is_pending,
                            ..
                        } = slot
                            && *is_pending
                        {
                            *is_pending = false;
                            pending.push((scope.clone(), index, create.clone(), cleanup.take()));
                        }
                    }
                }
                pending
            };
            if pending.is_empty() {
                break;
            }
            for (scope, index, create, cleanup) in pending {
                if let Some(cleanup) = cleanup {
                    let _ = cleanup.call(&JsValue::undefined(), &[], &mut self.context);
                }
                let result = create.call(&JsValue::undefined(), &[], &mut self.context);
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(js_error_as_plugin("useEffect", &error, |message| {
                            PluginError::job("useEffect", message)
                        }));
                    }
                };
                let cleanup = value.as_object().and_then(JsFunction::from_object);
                let mut state = self.state.0.borrow_mut();
                if let Some(crate::host::HookSlot::Effect {
                    cleanup: slot_cleanup,
                    ..
                }) = state
                    .hooks
                    .get_mut(&(instance_id, scope))
                    .and_then(|slots| slots.get_mut(index))
                {
                    *slot_cleanup = cleanup;
                }
            }
            pump_jobs(&mut self.context, &self.executor, "useEffect")?;
        }
        Ok(())
    }

    /// A row badge or pill item that starts failing disappears, and the host hears of a sidebar
    /// view; other surfaces keep their last tree.
    fn clear_failed_item(&mut self, instance_id: u64, error: &PluginError) {
        let mut state = self.state.0.borrow_mut();
        let state = &mut *state;
        let Some(instance) = state.instances.get_mut(&instance_id) else {
            return;
        };
        if state.sidebar_views.contains_key(&instance.registration_id) {
            let message = error.to_string();
            let event = PluginUiEvent::SidebarViewFailed {
                instance_id,
                message,
            };
            emit_event(&state.shared, event);
            return;
        }
        let item = matches!(
            instance.composer,
            Some(
                ComposerSurface::Item { .. }
                    | ComposerSurface::Toolbar { .. }
                    | ComposerSurface::NewWorkspace { .. }
                    | ComposerSurface::ChatFooter { .. }
            )
        );
        if !item
            && !state
                .workspace_row_badge_items
                .contains_key(&instance.registration_id)
        {
            return;
        }
        let tree = NeutralUiTree {
            panel_id: instance.panel_id.clone(),
            instance_id,
            revision: instance.revision,
            root: crate::NeutralNode::Empty,
            shortcuts: Default::default(),
        };
        instance.last_tree = Some(tree.clone());
        emit_event(&state.shared, PluginUiEvent::PanelRendered { tree });
    }

    /// Renders the components that read something else of a new directory.
    fn set_entities(&mut self, entities: Arc<crate::PluginEntities>) {
        let (watches, hosts_changed) = {
            let mut state = self.state.0.borrow_mut();
            let hosts_changed = state.entities.hosts != entities.hosts;
            (state.set_entities(entities), hosts_changed)
        };
        if hosts_changed {
            const PHASE: &str = "Paseo host cleanup";
            let kept = crate::host::keep_paseo_hosts(&mut self.context)
                .map_err(|error| PluginError::job(PHASE, error.to_string()))
                .and_then(|()| pump_jobs(&mut self.context, &self.executor, PHASE));
            if let Err(error) = kept {
                record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
            }
        }
        for (instance_id, watches) in watches {
            let context = &mut self.context;
            let changed = watches.iter().any(|changed| {
                let changed = changed.call(&JsValue::undefined(), &[], context);
                // The render shows what is wrong.
                !changed.is_ok_and(|changed| !changed.to_boolean())
            });
            if changed {
                let mut state = self.state.0.borrow_mut();
                state.dirty_instances.insert(instance_id);
            }
        }
        self.render_dirty_instances(false);
    }

    fn render_dirty_instances(
        &mut self,
        subscription: bool,
    ) -> (BTreeMap<u64, NeutralUiTree>, BTreeMap<u64, PluginError>) {
        let mut rendered = BTreeMap::new();
        let mut failures = BTreeMap::new();
        // An effect may set state, which asks for another render of its own.
        for _ in 0..NESTED_UPDATE_LIMIT {
            let dirty = {
                let mut state = self.state.0.borrow_mut();
                std::mem::take(&mut state.dirty_instances)
            };
            if dirty.is_empty() {
                return (rendered, failures);
            }
            for instance_id in dirty {
                match self.render_instance(instance_id, subscription) {
                    Ok(tree) => {
                        failures.remove(&instance_id);
                        rendered.insert(instance_id, tree);
                    }
                    Err(error) => {
                        record_error(
                            &self.state,
                            PluginUiDiagnosticKind::Render,
                            "reactive workspace panel render",
                            &error,
                        );
                        self.clear_failed_item(instance_id, &error);
                        rendered.remove(&instance_id);
                        failures.insert(instance_id, error);
                    }
                }
            }
        }
        let endless = !std::mem::take(&mut self.state.0.borrow_mut().dirty_instances).is_empty();
        if endless {
            record_error(
                &self.state,
                PluginUiDiagnosticKind::Render,
                "reactive workspace panel render",
                &PluginError::job(
                    "reactive workspace panel render",
                    "Maximum update depth exceeded",
                ),
            );
        }
        (rendered, failures)
    }

    fn dispatch_ui_event(
        &mut self,
        revision: u64,
        handler_id: u64,
        payload: Option<serde_json::Value>,
    ) -> Result<NeutralUiTree, PluginError> {
        match self.dispatch_ui_event_inner(revision, handler_id, payload) {
            Ok(tree) => Ok(tree),
            Err(DispatchError::Recorded(error)) => Err(error),
            Err(DispatchError::Unrecorded(error)) => {
                record_error(
                    &self.state,
                    PluginUiDiagnosticKind::Job,
                    "UI event dispatch",
                    &error,
                );
                Err(error)
            }
        }
    }

    fn dispatch_ui_event_inner(
        &mut self,
        revision: u64,
        handler_id: u64,
        payload: Option<serde_json::Value>,
    ) -> Result<NeutralUiTree, DispatchError> {
        let (instance_id, handler) = {
            let state = self.state.0.borrow();
            let mut found = None;
            for instance in state.instances.values() {
                if let Some(handler) = instance.event_handlers.get(&handler_id) {
                    if instance.revision == revision
                        || (revision.checked_add(1) == Some(instance.revision)
                            && instance.retained_handlers.contains(&handler_id))
                    {
                        found = Some((instance.id, handler.clone()));
                    }
                    break;
                }
            }
            let Some((instance_id, handler)) = found else {
                return Err(DispatchError::Unrecorded(stale_event_error(
                    revision, handler_id,
                )));
            };
            (instance_id, handler)
        };
        let result = if let Some(payload) = payload {
            let value = JsValue::from_json(&payload, &mut self.context).map_err(|error| {
                DispatchError::Unrecorded(PluginError::job(
                    "UI event dispatch",
                    format!("UI event payload is not JSON-compatible: {error}"),
                ))
            })?;
            handler.call(&JsValue::undefined(), &[value], &mut self.context)
        } else {
            handler.call(&JsValue::undefined(), &[], &mut self.context)
        }
        .map_err(|error| {
            js_error_as_plugin("UI event dispatch", &error, |message| {
                PluginError::job("UI event dispatch", message)
            })
        })?;
        observe_returned_promise(&result, "UI event dispatch", &mut self.context);
        pump_jobs(&mut self.context, &self.executor, "UI event dispatch")?;
        let (rendered, render_failures) = self.render_dirty_instances(false);
        if let Some(tree) = rendered.get(&instance_id) {
            return Ok(tree.clone());
        }
        if let Some(error) = render_failures.get(&instance_id) {
            return Err(DispatchError::Recorded(error.clone()));
        }
        let state = self.state.0.borrow();
        state
            .instances
            .get(&instance_id)
            .and_then(|instance| instance.last_tree.clone())
            .ok_or_else(|| {
                DispatchError::Unrecorded(PluginError::job(
                    "UI event dispatch",
                    "component has no rendered tree",
                ))
            })
    }

    fn html_frame_event(&mut self, frame: &str, event: crate::HtmlFrameEvent) {
        const NAME: &str = "HtmlFrame event";
        let called = crate::html_frame::dispatch(frame, event, &mut self.context)
            .map_err(|error| js_error_as_plugin(NAME, &error, |m| PluginError::job(NAME, m)));
        let result = called.and(pump_jobs(&mut self.context, &self.executor, NAME));
        if let Err(error) = result {
            record_error(&self.state, PluginUiDiagnosticKind::Job, NAME, &error);
        }
        self.render_dirty_instances(false);
    }

    fn select_command_center_item(
        &mut self,
        item_id: &str,
        target: &crate::CommandTarget,
    ) -> Result<(), PluginError> {
        let (on_select, kind) = {
            let state = self.state.0.borrow();
            let Some(item) = state.command_center_items.get(item_id) else {
                return Err(PluginError::ContributionValidation {
                    message: format!("unknown command-center item {item_id:?}"),
                });
            };
            (item.on_select.clone(), item.metadata.context.clone())
        };
        let Some(on_select) = on_select else {
            return Ok(());
        };
        self.run_command("command-center selection", &on_select, &kind, target)?;
        Ok(())
    }

    fn run_action(
        &mut self,
        action: &str,
        surfaces: &[u64],
        target: &crate::CommandTarget,
    ) -> Result<bool, PluginError> {
        const PHASE: &str = "action";
        let failed = |error: JsError| {
            js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message))
        };
        let (handlers, run) = {
            let state = self.state.0.borrow();
            let handlers: Vec<_> = surfaces
                .iter()
                .filter_map(|id| state.instances.get(id))
                .flat_map(|instance| instance.shortcuts.handlers_of(action))
                .collect();
            let mut actions = state.actions.values();
            let known = actions.find(|known| known.metadata.id == action);
            let run =
                known.and_then(|known| Some((known.run.clone()?, known.metadata.context.clone())));
            (handlers, run)
        };
        for handler in handlers {
            let event = ObjectInitializer::new(&mut self.context)
                .property(
                    js_string!("action"),
                    JsString::from(action),
                    Attribute::all(),
                )
                .build();
            let result = handler
                .call(&JsValue::undefined(), &[event.into()], &mut self.context)
                .map_err(failed)?;
            if crate::shortcuts::declined(&result, &mut self.context).map_err(failed)? {
                continue;
            }
            observe_returned_promise(&result, PHASE, &mut self.context);
            pump_jobs(&mut self.context, &self.executor, PHASE)?;
            self.render_dirty_instances(false);
            return Ok(true);
        }
        match run {
            Some((_, kind)) if kind != "global" && target.workspace_id.is_none() => Ok(false),
            Some((run, kind)) => self.run_command(PHASE, &run, &kind, target),
            None => Ok(false),
        }
    }

    /// Calls `command` with the context upstream's `runPluginAction` builds. A workspace or agent
    /// command does nothing when the user is not in one.
    fn run_command(
        &mut self,
        phase: &'static str,
        command: &JsFunction,
        kind: &str,
        target: &crate::CommandTarget,
    ) -> Result<bool, PluginError> {
        let failed = |error: JsError| {
            js_error_as_plugin(phase, &error, |message| PluginError::job(phase, message))
        };
        let Some(input) = command_context(kind, target, &mut self.context).map_err(failed)? else {
            return Ok(false);
        };
        let result = command
            .call(&JsValue::undefined(), &[input.into()], &mut self.context)
            .map_err(failed)?;
        observe_returned_promise(&result, phase, &mut self.context);
        pump_jobs(&mut self.context, &self.executor, phase)?;
        self.render_dirty_instances(false);
        Ok(true)
    }

    fn press_composer_pill(&mut self, pill_key: &str, path: &[String]) -> Result<(), PluginError> {
        let on_press = {
            let state = self.state.0.borrow();
            let Some(pill) = state.composer_pills.get(pill_key) else {
                return Err(PluginError::ContributionValidation {
                    message: format!("unknown composer pill {pill_key:?}"),
                });
            };
            match pill.behavior.at(path) {
                Some(crate::host::PillBehavior::Action(on_press))
                    if pill.metadata.accepts_press(path) =>
                {
                    on_press.clone()
                }
                _ => return Ok(()),
            }
        };
        let result = self.call_reporting("composer pill press", &on_press, &[])?;
        observe_returned_promise(&result, "composer pill press", &mut self.context);
        self.track_pending_press(pill_key, &result);
        pump_jobs(&mut self.context, &self.executor, "composer pill press")?;
        self.render_dirty_instances(false);
        Ok(())
    }

    /// Calls `callback`, telling the user what it throws.
    fn call_reporting(
        &mut self,
        phase: &'static str,
        callback: &JsFunction,
        args: &[JsValue],
    ) -> Result<JsValue, PluginError> {
        let called = callback.call(&JsValue::undefined(), args, &mut self.context);
        called.map_err(|error| {
            let failure =
                js_error_as_plugin(phase, &error, |message| PluginError::job(phase, message));
            if let Ok(reason) = error.into_opaque(&mut self.context) {
                emit_pill_failure(&reason, &mut self.context);
            }
            failure
        })
    }

    fn transform_timeline(
        &mut self,
        items: &[crate::TimelineTransformInput],
    ) -> Vec<Option<Vec<crate::TransformedTimelineItem>>> {
        const PHASE: &str = "timeline transform";
        let mut outputs = Vec::with_capacity(items.len());
        for item in items {
            let output = crate::timeline_transform::transform(item, &mut self.context);
            outputs.push(output.unwrap_or_else(|error| {
                let error =
                    js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message));
                record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
                None
            }));
        }
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, PHASE) {
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
        }
        self.render_dirty_instances(false);
        outputs
    }

    fn run_slash_command(
        &mut self,
        name: &str,
        args: &str,
        target: &crate::CommandTarget,
    ) -> Result<(), PluginError> {
        const PHASE: &str = "slash command";
        let failed = |error: JsError| {
            js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message))
        };
        let command = {
            let state = self.state.0.borrow();
            let mut commands = state.slash_commands.values();
            commands
                .find(|command| command.metadata.name == name)
                .map(|command| (command.on_submit.clone(), command.metadata.context.clone()))
        };
        let Some((on_submit, kind)) = command else {
            return Ok(());
        };
        let Some(input) = command_context(&kind, target, &mut self.context).map_err(failed)? else {
            return Ok(());
        };
        let args = JsString::from(args);
        input
            .set(js_string!("args"), args, true, &mut self.context)
            .map_err(failed)?;
        let result = self.call_reporting(PHASE, &on_submit, &[input.into()])?;
        observe_returned_promise(&result, PHASE, &mut self.context);
        let promise = result.as_object();
        if let Some(promise) = promise.and_then(|object| JsPromise::from_object(object).ok()) {
            let rejected = NativeFunction::from_fn_ptr(|_, args, context| {
                let reason = args.first().cloned().unwrap_or_default();
                emit_pill_failure(&reason, context);
                Ok(JsValue::undefined())
            })
            .to_js_function(self.context.realm());
            let _ = promise.then(None, Some(rejected), &mut self.context);
        }
        pump_jobs(&mut self.context, &self.executor, PHASE)?;
        self.render_dirty_instances(false);
        Ok(())
    }

    fn set_sidebar_view(&mut self, selection: Option<&str>) {
        const PHASE: &str = "sidebar view change";
        let published = crate::sidebar_view::publish(selection, &mut self.context)
            .map_err(|error| {
                js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message))
            })
            .and_then(|()| pump_jobs(&mut self.context, &self.executor, PHASE));
        if let Err(error) = published {
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
        }
        self.render_dirty_instances(false);
    }

    fn open_notification(&mut self, opened: &crate::PluginNotificationOpened) {
        const PHASE: &str = "notification open";
        let context = &mut self.context;
        let target = crate::CommandTarget::default();
        let result = command_context("global", &target, context).and_then(|capabilities| {
            let capabilities = capabilities.expect("the global context needs no target");
            crate::notification_open::open(opened, &capabilities, context)
        });
        if let Err(error) = result {
            let error =
                js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message));
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
            let id = opened.notification_id.clone();
            let _ = crate::notification_open::finished(id, false, &mut self.context);
        }
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, PHASE) {
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
        }
        self.render_dirty_instances(false);
    }

    /// Marks the pill pending until the promise its press returned settles.
    fn track_pending_press(&mut self, pill_key: &str, result: &JsValue) {
        let Some(promise) = result
            .as_object()
            .and_then(|object| JsPromise::from_object(object).ok())
        else {
            return;
        };
        set_pill_pending(&self.state, pill_key, true);
        let settled = |failed: bool, context: &mut Context| {
            NativeFunction::from_copy_closure_with_captures(
                |_, args, (key, failed): &(String, bool), context| {
                    if *failed {
                        let reason = args.first().cloned().unwrap_or_default();
                        emit_pill_failure(&reason, context);
                    }
                    set_pill_pending(&HostStateHandle::get(context)?, key, false);
                    Ok(JsValue::undefined())
                },
                (pill_key.to_owned(), failed),
            )
            .to_js_function(context.realm())
        };
        let resolved = settled(false, &mut self.context);
        let rejected = settled(true, &mut self.context);
        let _ = promise.then(Some(resolved), Some(rejected), &mut self.context);
    }

    fn subscription_event(
        &mut self,
        operation_id: u64,
        event: Result<RpcSubscriptionEvent, &'static str>,
    ) {
        const PHASE: &str = "RPC subscription";
        if let Err(error) =
            crate::host::deliver_subscription(operation_id, event, &mut self.context)
        {
            let error =
                js_error_as_plugin(PHASE, &error, |message| PluginError::job(PHASE, message));
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
        }
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, PHASE) {
            record_error(&self.state, PluginUiDiagnosticKind::Job, PHASE, &error);
        }
        self.render_dirty_instances(true);
    }

    fn complete_rpc(&mut self, operation_id: u64, result: Result<RpcOutput, HostCallError>) {
        let operation = {
            let mut state = self.state.0.borrow_mut();
            state.pending_operations.remove(&operation_id)
        };
        let Some(PendingOperation::Rpc {
            resolvers,
            output,
            method,
        }) = operation
        else {
            return;
        };
        let settle = match result {
            Ok(value) => match rpc_js_value(&output, value, &mut self.context) {
                Ok(value) => (true, value),
                Err(message) => (
                    false,
                    native_error_value(
                        format!("plugin RPC {method:?} output validation failed: {message}"),
                        &mut self.context,
                    ),
                ),
            },
            Err(error) => (
                false,
                native_error_value(
                    format!("plugin RPC {method:?} host call failed: {error}"),
                    &mut self.context,
                ),
            ),
        };
        let _ = match settle {
            (true, value) => {
                resolvers
                    .resolve
                    .call(&JsValue::undefined(), &[value], &mut self.context)
            }
            (false, value) => {
                resolvers
                    .reject
                    .call(&JsValue::undefined(), &[value], &mut self.context)
            }
        };
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, "RPC completion") {
            record_error(
                &self.state,
                PluginUiDiagnosticKind::Job,
                "RPC completion",
                &error,
            );
        }
        self.render_dirty_instances(false);
    }

    fn shutdown(&mut self) -> Result<PluginUiShutdownReport, PluginError> {
        let (cleanup, already_invoked) = {
            let mut state = self.state.0.borrow_mut();
            state.active = false;
            if state.cleanup_invoked {
                (None, true)
            } else {
                state.cleanup_invoked = true;
                (state.cleanup.take(), false)
            }
        };
        if already_invoked {
            return Ok(PluginUiShutdownReport {
                cleanup_invoked: false,
                cleanup_error: None,
                contributions_removed: false,
            });
        }

        cancel_pending_operations(&self.state, &mut self.context);
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, "shutdown cancellation") {
            record_error(
                &self.state,
                PluginUiDiagnosticKind::Job,
                "shutdown cancellation",
                &error,
            );
        }
        let cleanup_was_registered = cleanup.is_some();
        let cleanup_error = if let Some(cleanup) = cleanup {
            match cleanup.call(&JsValue::undefined(), &[], &mut self.context) {
                Ok(value) => settle_maybe_promise(
                    value,
                    &mut self.context,
                    &self.executor,
                    "cleanup",
                    |message| PluginError::Cleanup { message },
                )
                .err(),
                Err(error) => Some(js_error_as_plugin("cleanup", &error, |message| {
                    PluginError::Cleanup {
                        message: format!("plugin cleanup threw: {message}"),
                    }
                })),
            }
        } else {
            Some(PluginError::Cleanup {
                message: "plugin cleanup function was not registered".to_owned(),
            })
        };
        cancel_pending_operations(&self.state, &mut self.context);
        {
            let mut state = self.state.0.borrow_mut();
            state.remove_all_contributions();
            state.instances.clear();
        }
        Ok(PluginUiShutdownReport {
            cleanup_invoked: cleanup_was_registered,
            cleanup_error,
            contributions_removed: true,
        })
    }
}

fn set_pill_pending(state: &HostStateHandle, pill_key: &str, pending: bool) {
    let mut state = state.0.borrow_mut();
    if let Some(pill) = state.composer_pills.get_mut(pill_key) {
        pill.metadata.pending = pending;
        state.publish_composer_pills();
    }
}

fn emit_pill_failure(reason: &JsValue, context: &mut Context) {
    let message = describe_js_value(reason, context);
    if let Ok(state) = HostStateHandle::get(context) {
        emit_event(
            &state.0.borrow().shared,
            PluginUiEvent::ComposerPillFailed { message },
        );
    }
}

/// The component a composer surface draws, with the registration that owns it.
fn composer_component(
    state: &PluginClientHostState,
    surface: &ComposerSurface,
    input: &PanelRenderInput,
) -> Option<(u64, JsFunction)> {
    let pill = |key: &str| {
        state.composer_pills.get(key).filter(|pill| {
            pill.metadata.workspace_id == input.workspace_id
                && pill.metadata.agent() == input.agent_id.as_deref()
        })
    };
    let item = |id: &str| {
        state
            .composer_pill_items
            .values()
            .find(|item| item.metadata.id == id)
    };
    match surface {
        ComposerSurface::Toolbar { id, .. }
        | ComposerSurface::NewWorkspace { id, .. }
        | ComposerSurface::ChatFooter { id, .. } => {
            let items = match surface {
                ComposerSurface::Toolbar { .. } => &state.composer_items,
                ComposerSurface::ChatFooter { .. } => &state.chat_footer_items,
                _ => &state.new_workspace_items,
            };
            let item = items.values().find(|item| item.metadata == *id)?;
            Some((item.registration_id, item.component.clone()))
        }
        ComposerSurface::Item { id, .. } => {
            let item = item(id)?;
            Some((item.registration_id, item.component.clone()))
        }
        ComposerSurface::ItemPopover { id } => {
            let registration_id = item(id)?.registration_id;
            let owner = state.instances.values().find(|instance| {
                instance.registration_id == registration_id
                    && matches!(instance.composer, Some(ComposerSurface::Item { .. }))
                    && instance.input.workspace_id == input.workspace_id
                    && instance.input.agent_id == input.agent_id
            })?;
            let content = state.item_popovers.get(&owner.id)?;
            Some((registration_id, content.clone()))
        }
        ComposerSurface::Icon { key } => {
            let pill = pill(key)?;
            Some((pill.registration_id, pill.icon.clone()?))
        }
        ComposerSurface::MenuIcon { key, path } => {
            let pill = pill(key)?;
            let icon = pill.behavior.item(path)?.icon.clone()?;
            Some((pill.registration_id, icon))
        }
        ComposerSurface::PillPopover { key, path } => {
            let pill = pill(key)?;
            match pill.behavior.at(path)? {
                crate::host::PillBehavior::Popover(content)
                    if !pill.metadata.hidden && !pill.metadata.disabled =>
                {
                    Some((pill.registration_id, content.clone()))
                }
                _ => None,
            }
        }
    }
}

/// Upstream's `PluginGlobalCommandContext`, or the workspace or agent one.
fn command_context(
    kind: &str,
    target: &crate::CommandTarget,
    context: &mut Context,
) -> boa_engine::JsResult<Option<JsObject>> {
    let mut properties = vec![("context", JsString::from(kind).into())];
    let mut agent_id = None;
    if kind != "global" {
        let id = target.workspace_id.as_deref().unwrap_or_default();
        let named = JsString::from(id).into();
        let mut workspace = crate::host::find_entity("workspaces", Some(&named), context)?;
        // The command can run before the host published its directory.
        if workspace.is_null() {
            workspace = ObjectInitializer::new(context)
                .property(js_string!("id"), named, Attribute::all())
                .build()
                .into();
        }
        if kind == "agent" {
            let Some(id) = &target.agent_id else {
                return Ok(None);
            };
            let named = JsString::from(id.as_str()).into();
            let agent = crate::host::find_entity("agents", Some(&named), context)?;
            if agent.is_null() {
                return Ok(None);
            }
            properties.push(("agent", agent));
            agent_id = Some(id.clone());
        }
        let layout = crate::host::create_workspace_layout_handle(id, context)?;
        properties.push(("workspace", workspace));
        properties.push(("workspaceLayout", layout.into()));
    }
    let paseo = HostStateHandle::get(context)?
        .0
        .borrow()
        .client_paseo
        .clone();
    let paseo = paseo.map_or_else(JsValue::undefined, JsValue::from);
    properties.push(("paseo", paseo));
    if kind != "global" {
        let workspace_id = target.workspace_id.clone();
        let open_panel = NativeFunction::from_copy_closure_with_captures(
            crate::host::command_open_panel,
            (workspace_id, agent_id),
        );
        let open_panel = open_panel.to_js_function(context.realm());
        properties.push(("openPanel", open_panel.into()));
    }
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> boa_engine::JsResult<JsValue>;
    let functions: [(&str, Native); 5] = [
        ("rpc", crate::host::client_rpc),
        ("openScreen", open_screen),
        ("openSurface", open_surface),
        ("openSettings", crate::host::client_open_settings),
        ("composers", crate::composer::composers),
    ];
    for (name, function) in functions {
        let function = NativeFunction::from_copy_closure(function);
        let function = function.to_js_function(context.realm());
        properties.push((name, function.into()));
    }
    // All of them survive a plugin's `{...context}`.
    let mut input = ObjectInitializer::new(context);
    for (name, value) in properties {
        input.property(JsString::from(name), value, Attribute::all());
    }
    Ok(Some(input.build()))
}

fn observe_returned_promise(value: &JsValue, phase: &'static str, context: &mut Context) {
    let Some(object) = value.as_object() else {
        return;
    };
    let Ok(promise) = JsPromise::from_object(object) else {
        return;
    };
    let rejected =
        NativeFunction::from_copy_closure_with_captures(async_rejection_diagnostic, phase)
            .to_js_function(context.realm());
    let _ = promise.then(None, Some(rejected), context);
}

fn async_rejection_diagnostic(
    _this: &JsValue,
    args: &[JsValue],
    phase: &&'static str,
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let reason = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let message = describe_js_value(&reason, context);
    if let Ok(state) = HostStateHandle::get(context) {
        let shared = state.0.borrow().shared.clone();
        emit_diagnostic(
            &shared,
            PluginUiDiagnostic::new(
                PluginUiDiagnosticKind::Job,
                *phase,
                format!("asynchronous rejection: {message}"),
            ),
        );
    }
    Ok(JsValue::undefined())
}

pub(crate) fn accepts_bytes(schema: &PluginSchemaShape) -> bool {
    use PluginSchemaShape::*;
    match schema {
        Uint8Array | Unknown => true,
        Optional(inner)
        | Default(inner, _)
        | Catch(inner, _)
        | Coerce(inner)
        | Trimmed(inner)
        | Lowercase(inner)
        | Uppercase(inner)
        | Positive(inner)
        | Nonnegative(inner)
        | Negative(inner)
        | Finite(inner)
        | MultipleOf(inner, _)
        | Described { inner, .. }
        | Bounded { inner, .. }
        | StringFormat { inner, .. }
        | Nullable { inner } => accepts_bytes(inner),
        Union { options } => options.iter().any(accepts_bytes),
        _ => false,
    }
}
pub(crate) fn rpc_js_value(
    schema: &PluginSchemaShape,
    value: RpcOutput,
    context: &mut Context,
) -> boa_engine::JsResult<JsValue> {
    match value {
        RpcOutput::Binary(bytes) if accepts_bytes(schema) => {
            Ok(boa_engine::object::builtins::JsUint8Array::from_iter(bytes, context)?.into())
        }
        RpcOutput::Binary(_) => Err(JsNativeError::typ()
            .with_message("unexpected binary RPC output")
            .into()),
        RpcOutput::File { bytes, stat } => {
            let bytes = boa_engine::object::builtins::JsUint8Array::from_iter(bytes, context)?;
            let file = JsValue::from_json(&stat, context)?;
            if let Some(file) = file.as_object() {
                file.create_data_property_or_throw(js_string!("bytes"), bytes, context)?;
            }
            Ok(file)
        }
        RpcOutput::Json(value) => match schema
            .validate_input(value.as_ref())
            .map_err(|message| JsNativeError::typ().with_message(message))?
        {
            Some(value) => JsValue::from_json(&value, context),
            None => Ok(JsValue::undefined()),
        },
    }
}

fn cancel_pending_operations(state: &HostStateHandle, context: &mut Context) {
    let (host, operations) = {
        let mut state = state.0.borrow_mut();
        (
            state.host.clone(),
            std::mem::take(&mut state.pending_operations)
                .into_iter()
                .collect::<Vec<_>>(),
        )
    };
    for (operation_id, operation) in operations {
        match operation {
            PendingOperation::Rpc {
                resolvers, method, ..
            } => {
                host.cancel_rpc(operation_id);
                let value = native_error_value(
                    format!(
                        "plugin RPC {method:?} was cancelled because the plugin client runtime stopped"
                    ),
                    context,
                );
                let _ = resolvers
                    .reject
                    .call(&JsValue::undefined(), &[value], context);
            }
            PendingOperation::Releasing(waiter) => {
                if let Some((_, resolvers)) = waiter {
                    let reason =
                        native_error_value("plugin client runtime stopped".into(), context);
                    let _ = resolvers
                        .reject
                        .call(&JsValue::undefined(), &[reason], context);
                }
            }
            PendingOperation::Subscription(operation) => {
                host.cancel_rpc(operation_id);
                if let Some(ready) = operation.ready {
                    let reason =
                        native_error_value("plugin client runtime stopped".into(), context);
                    let _ = ready.reject.call(&JsValue::undefined(), &[reason], context);
                }
            }
        }
    }
}

fn file_tab(input: &PanelRenderInput) -> Option<&str> {
    input.file.as_ref().map(|file| file.tab_id.as_str())
}

fn create_panel_props(
    input: &PanelRenderInput,
    instance_id: u64,
    timeline: Option<(Arc<TimelineRenderInput>, JsObject)>,
    kind: Option<crate::host::RegistrationKind>,
    composer: Option<(u64, ComposerSurface)>,
    context: &mut Context,
) -> Result<JsObject, JsError> {
    let colors = {
        let mut colors = ObjectInitializer::new(context);
        for (name, value) in &input.theme.colors {
            colors.property(
                JsString::from(name.as_str()),
                JsString::from(value.as_str()),
                Attribute::all(),
            );
        }
        colors.build()
    };
    let font_size = {
        let mut sizes = ObjectInitializer::new(context);
        for (name, value) in &input.theme.font_size {
            sizes.property(JsString::from(name.as_str()), *value, Attribute::all());
        }
        sizes.build()
    };
    let theme = {
        let mut theme = ObjectInitializer::new(context);
        theme.property(js_string!("fontSize"), font_size, Attribute::all());
        theme.property(js_string!("colors"), colors, Attribute::all());
        theme.build()
    };
    let layout = {
        let mut layout = ObjectInitializer::new(context);
        layout.property(
            js_string!("compact"),
            input.layout.compact,
            Attribute::all(),
        );
        // The SDK uses the web platform for desktop hosts.
        let platform = timeline
            .as_ref()
            .map_or("web", |(item, _)| item.platform.as_str());
        layout.property(
            js_string!("platform"),
            JsString::from(platform),
            Attribute::all(),
        );
        layout.build()
    };
    let host = {
        let mut host = ObjectInitializer::new(context);
        host.property(
            js_string!("id"),
            JsString::from(input.host_id.as_str()),
            Attribute::all(),
        );
        let label = if input.host_label.is_empty() {
            &input.host_id
        } else {
            &input.host_label
        };
        host.property(
            js_string!("label"),
            JsString::from(label.as_str()),
            Attribute::all(),
        );
        host.build()
    };
    if let Some((input, schema)) = timeline {
        let invalid = || JsNativeError::typ().with_message("invalid timeline data");
        let parse = schema
            .get(js_string!("safeParse"), context)?
            .as_callable()
            .ok_or_else(invalid)?;
        let data = JsValue::from_json(&input.data, context)?;
        let parsed = parse
            .call(&schema.into(), &[data], context)?
            .as_object()
            .ok_or_else(invalid)?;
        if !parsed.get(js_string!("success"), context)?.to_boolean() {
            return Err(invalid().into());
        }
        let data = parsed.get(js_string!("data"), context)?;
        let date = context.intrinsics().constructors().date().constructor();
        let timestamp =
            date.construct(&[JsValue::from(input.timestamp_ms as f64)], None, context)?;
        let item = ObjectInitializer::new(context)
            .property(js_string!("type"), js_string!("plugin"), Attribute::all())
            .property(
                js_string!("kind"),
                JsString::from(input.kind.as_str()),
                Attribute::all(),
            )
            .property(
                js_string!("version"),
                input.version as f64,
                Attribute::all(),
            )
            .property(js_string!("data"), data, Attribute::all())
            .build();
        return Ok(ObjectInitializer::new(context)
            .property(
                js_string!("agentId"),
                JsString::from(input.agent_id.as_str()),
                Attribute::all(),
            )
            .property(js_string!("timestamp"), timestamp, Attribute::all())
            .property(js_string!("item"), item, Attribute::all())
            .property(js_string!("host"), host, Attribute::all())
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all())
            .build());
    }
    if let Some((instance_id, surface)) = composer {
        let mut props = ObjectInitializer::new(context);
        props
            .property(js_string!("host"), host, Attribute::all())
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all());
        // These read where they are from `useComposer` or `useNewWorkspace`.
        if matches!(
            surface,
            ComposerSurface::Toolbar { .. } | ComposerSurface::NewWorkspace { .. }
        ) {
            return Ok(props.build());
        }
        props.property(
            js_string!("workspaceId"),
            JsString::from(input.workspace_id.as_str()),
            Attribute::all(),
        );
        if let Some(agent) = &input.agent_id {
            let agent = JsString::from(agent.as_str());
            props.property(js_string!("agentId"), agent, Attribute::all());
        }
        if matches!(
            surface,
            ComposerSurface::Icon { .. }
                | ComposerSurface::MenuIcon { .. }
                | ComposerSurface::PillPopover { .. }
        ) {
            let kind = match input.agent_id {
                Some(_) => js_string!("agent"),
                None => js_string!("workspace"),
            };
            props.property(js_string!("context"), kind, Attribute::all());
        }
        match surface {
            ComposerSurface::Icon { .. } | ComposerSurface::MenuIcon { .. } => {
                let pill = matches!(surface, ComposerSurface::Icon { .. });
                props
                    .property(
                        js_string!("size"),
                        match input.agent_id {
                            Some(_) if pill => COMPOSER_PILL_ICON_SIZE,
                            _ => BUTTON_ICON_SIZE,
                        },
                        Attribute::all(),
                    )
                    .property(
                        js_string!("color"),
                        JsString::from(
                            input
                                .theme
                                .colors
                                .get("foregroundMuted")
                                .map_or("", String::as_str),
                        ),
                        Attribute::all(),
                    );
            }
            ComposerSurface::Item { .. } => {
                props
                    .function(
                        item_callback(item_open_popover, instance_id),
                        js_string!("openPopover"),
                        1,
                    )
                    .function(
                        item_callback(item_open_screen, instance_id),
                        js_string!("openScreen"),
                        1,
                    );
            }
            ComposerSurface::ItemPopover { .. } => {
                props
                    .function(
                        item_callback(item_close_popover, instance_id),
                        js_string!("close"),
                        0,
                    )
                    .function(
                        item_callback(item_open_screen, instance_id),
                        js_string!("openScreen"),
                        1,
                    );
            }
            ComposerSurface::ChatFooter { .. } => {
                props.function(
                    item_callback(item_open_screen, instance_id),
                    js_string!("openScreen"),
                    1,
                );
            }
            ComposerSurface::PillPopover { .. } => {
                props.function(
                    item_callback(item_close_popover, instance_id),
                    js_string!("close"),
                    0,
                );
            }
            ComposerSurface::Toolbar { .. } | ComposerSurface::NewWorkspace { .. } => {}
        }
        return Ok(props.build());
    }
    if input.location == SIDEBAR_POPOVER {
        return Ok(ObjectInitializer::new(context)
            .property(js_string!("host"), host, Attribute::all())
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all())
            .function(
                item_callback(item_close_popover, instance_id),
                js_string!("close"),
                0,
            )
            .function(
                item_callback(item_open_screen, instance_id),
                js_string!("openScreen"),
                1,
            )
            .build());
    }
    use crate::host::RegistrationKind;
    if kind == Some(RegistrationKind::WorkspaceRowBadgeItem) {
        return Ok(ObjectInitializer::new(context)
            .property(js_string!("host"), host, Attribute::all())
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all())
            .property(
                js_string!("workspaceId"),
                JsString::from(input.workspace_id.as_str()),
                Attribute::all(),
            )
            .build());
    }
    if kind == Some(RegistrationKind::SidebarView) {
        let props = ObjectInitializer::new(context)
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all())
            .build();
        crate::sidebar_view::extend_props(&props, input, context)?;
        return Ok(props);
    }
    if let Some(
        RegistrationKind::Screen
        | RegistrationKind::SidebarHeaderItem
        | RegistrationKind::SidebarFooterItem
        | RegistrationKind::SidebarFooterIcon,
    ) = kind
    {
        let sidebar = kind != Some(RegistrationKind::Screen);
        let route = match &input.current_screen {
            Some((id, params)) if sidebar => serde_json::json!({"screenId":id,"params":params}),
            Some((_, params)) => serde_json::json!(params),
            None => serde_json::Value::Null,
        };
        let route = JsValue::from_json(&route, context)?;
        let navigation = (!sidebar).then(|| host_navigation(input.browser_available, context));
        let mut props = ObjectInitializer::new(context);
        props
            .property(js_string!("host"), host, Attribute::all())
            .property(js_string!("theme"), theme, Attribute::all())
            .property(js_string!("layout"), layout, Attribute::all())
            .function(
                if sidebar {
                    item_callback(item_open_screen, instance_id)
                } else {
                    NativeFunction::from_copy_closure(open_screen)
                },
                js_string!("openScreen"),
                1,
            );
        if sidebar {
            props
                .property(js_string!("currentScreen"), route, Attribute::all())
                .function(
                    item_callback(item_open_popover, instance_id),
                    js_string!("openPopover"),
                    1,
                );
        } else {
            props.property(js_string!("params"), route, Attribute::all());
        }
        if let Some(navigation) = navigation {
            props.property(js_string!("navigation"), navigation, Attribute::all());
        }
        return Ok(props.build());
    }
    let navigation = host_navigation(input.browser_available, context);

    let params = JsObject::with_object_proto(context.intrinsics());
    let agent_id = input.agent_id.as_deref().map(JsString::from);
    if let Some(id) = &agent_id {
        params.create_data_property_or_throw(js_string!("agentId"), id.clone(), context)?;
    }
    params.set_integrity_level(IntegrityLevel::Frozen, context)?;
    let tab_id = format!(
        "{}:{}:{}",
        input.workspace_id,
        input.agent_id.as_deref().unwrap_or(""),
        input.location
    );
    let tab_id = file_tab(input).unwrap_or(&tab_id);
    let tab = crate::file_panel::tab(tab_id, input.tab_state.as_ref(), instance_id, context)?;
    let mut props = ObjectInitializer::new(context);
    if !input.workspace_id.is_empty() {
        let panel_context = if let Some(id) = agent_id {
            props.property(js_string!("agentId"), id, Attribute::all());
            js_string!("agent")
        } else {
            js_string!("workspace")
        };
        props.property(js_string!("context"), panel_context, Attribute::all());
        props.property(js_string!("params"), params, Attribute::all());
        props.property(js_string!("tab"), tab, Attribute::all());
        props.property(js_string!("revision"), 0.0, Attribute::all());
        props.property(
            js_string!("workspaceId"),
            JsString::from(input.workspace_id.as_str()),
            Attribute::all(),
        );
    }
    props.property(
        js_string!("location"),
        JsString::from(input.location.as_str()),
        Attribute::all(),
    );
    props.property(js_string!("host"), host, Attribute::all());
    props.property(js_string!("theme"), theme, Attribute::all());
    props.property(js_string!("layout"), layout, Attribute::all());
    props.function(
        NativeFunction::from_copy_closure(open_screen),
        js_string!("openScreen"),
        1,
    );
    props.property(js_string!("navigation"), navigation, Attribute::all());
    Ok(props.build())
}

/// The `navigation` prop of screens and workspace panels.
pub(crate) fn host_navigation(browser_available: bool, context: &mut Context) -> JsObject {
    let mut navigation = ObjectInitializer::new(context);
    navigation
        .property(js_string!("supportsFocusHost"), true, Attribute::all())
        .function(
            NativeFunction::from_copy_closure(navigation_open_agent),
            js_string!("openAgent"),
            1,
        )
        .function(
            NativeFunction::from_copy_closure(navigation_open_workspace),
            js_string!("openWorkspace"),
            1,
        );
    if browser_available {
        navigation.function(
            NativeFunction::from_copy_closure(navigation_open_browser),
            js_string!("openBrowser"),
            1,
        );
    }
    navigation.build()
}

type ItemCallback = fn(&JsValue, &[JsValue], &(u64,), &mut Context) -> Result<JsValue, JsError>;

fn item_callback(callback: ItemCallback, instance_id: u64) -> NativeFunction {
    NativeFunction::from_copy_closure_with_captures(callback, (instance_id,))
}

/// Upstream `PILL_ICON_SIZE`.
const COMPOSER_PILL_ICON_SIZE: u32 = 14;
/// In the header and in menus.
const BUTTON_ICON_SIZE: u32 = 16;
/// How often effects may ask for another render in a row, as React allows.
const NESTED_UPDATE_LIMIT: usize = 50;

/// Tells the host to show or hide the popover of a mounted pill or sidebar item.
fn request_popover(instance_id: u64, open: bool, context: &Context) -> Result<(), JsError> {
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    let Some(instance) = state.instances.get(&instance_id) else {
        return Ok(());
    };
    let surface = match &instance.composer {
        Some(ComposerSurface::Item { id, .. }) => ComposerSurface::ItemPopover { id: id.clone() },
        Some(surface) => surface.clone(),
        None => {
            let event = PluginUiEvent::SidebarPopover { instance_id, open };
            emit_event(&state.shared, event);
            return Ok(());
        }
    };
    emit_event(
        &state.shared,
        PluginUiEvent::ComposerPopover {
            surface,
            workspace_id: instance.input.workspace_id.clone(),
            agent_id: instance.input.agent_id.clone().unwrap_or_default(),
            open,
        },
    );
    Ok(())
}

fn item_open_popover(
    _: &JsValue,
    args: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let content = args.first().cloned().unwrap_or_default();
    let content = crate::host::component_function(&content, context)?
        .ok_or_else(|| crate::host::type_error("openPopover takes a component"))?;
    {
        let handle = HostStateHandle::get(context)?;
        let mut state = handle.0.borrow_mut();
        if !state.instances.contains_key(instance_id) {
            return Ok(JsValue::undefined());
        }
        state.item_popovers.insert(*instance_id, content);
    }
    request_popover(*instance_id, true, context)?;
    Ok(JsValue::undefined())
}

fn item_close_popover(
    _: &JsValue,
    _: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> Result<JsValue, JsError> {
    request_popover(*instance_id, false, context)?;
    Ok(JsValue::undefined())
}

fn item_open_screen(
    this: &JsValue,
    args: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> Result<JsValue, JsError> {
    open_screen(this, args, context)?;
    request_popover(*instance_id, false, context)?;
    Ok(JsValue::undefined())
}

/// The pre-0.11 `openSurface(id)`.
pub(crate) fn open_surface(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let id = args.first().cloned().unwrap_or_default();
    let input = ObjectInitializer::new(context)
        .property(js_string!("screenId"), id, Attribute::all())
        .build();
    open_screen(this, &[input.into()], context)
}

pub(crate) fn open_screen(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let invalid = || JsNativeError::error().with_message("openScreen takes { screenId, params? }");
    let input = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(invalid)?;
    if !input.has_property(js_string!("screenId"), context)? {
        return Err(invalid().into());
    }
    let id = input.get(js_string!("screenId"), context)?;
    let screen_id = id.to_string(context)?.to_std_string_escaped();
    let handle = HostStateHandle::get(context)?;
    if !id.is_string()
        || !handle
            .0
            .borrow()
            .screens
            .values()
            .any(|s| s.metadata.id == screen_id)
    {
        return Err(JsNativeError::error()
            .with_message(format!("Plugin screen is unavailable: {screen_id}"))
            .into());
    }
    let mut params = BTreeMap::new();
    let value = input.get(js_string!("params"), context)?;
    if !value.is_undefined() {
        let object = value
            .as_object()
            .filter(|o| !o.is_array() && !o.is_callable())
            .ok_or_else(|| {
                JsNativeError::error()
                    .with_message("Plugin screen params must be an object of strings")
            })?;
        for (key, name) in crate::host::own_string_keys(&object, context)? {
            let entry = object.get(key, context)?.as_string().ok_or_else(|| {
                JsNativeError::error()
                    .with_message(format!("Plugin screen param {name} must be a string"))
            })?;
            params.insert(name, entry.to_std_string_escaped());
        }
    }
    emit_event(
        &handle.0.borrow().shared,
        PluginUiEvent::OpenScreenRequested { screen_id, params },
    );
    Ok(JsValue::undefined())
}

/// Reads the `{ [id], serverId?, focusHost? }` input shared by `openAgent` and `openWorkspace`.
fn navigation_target(
    args: &[JsValue],
    id: &str,
    context: &mut Context,
) -> Result<(String, Option<String>, bool), JsError> {
    let invalid = || crate::host::type_error(format!("{id} is required."));
    let options = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(invalid)?;
    let target = options
        .get(JsString::from(id), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(invalid)?;
    let focus_host = options.get(js_string!("focusHost"), context)?.to_boolean();
    Ok((target, navigation_server(&options, context)?, focus_host))
}

fn navigation_server(options: &JsObject, context: &mut Context) -> Result<Option<String>, JsError> {
    let server = options.get(js_string!("serverId"), context)?;
    if server.is_null_or_undefined() {
        return Ok(None);
    }
    server
        .as_string()
        .map(|server| Some(server.to_std_string_escaped()))
        .ok_or_else(|| crate::host::type_error("serverId must be a string."))
}

fn navigation_open_agent(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let (agent_id, server_id, focus_host) = navigation_target(args, "agentId", context)?;
    emit_event(
        &HostStateHandle::get(context)?.0.borrow().shared,
        PluginUiEvent::OpenAgentRequested {
            agent_id,
            server_id,
            focus_host,
        },
    );
    Ok(JsValue::undefined())
}

fn navigation_open_workspace(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let (workspace_id, server_id, focus_host) = navigation_target(args, "workspaceId", context)?;
    emit_event(
        &HostStateHandle::get(context)?.0.borrow().shared,
        PluginUiEvent::OpenWorkspaceRequested {
            workspace_id,
            server_id,
            focus_host,
        },
    );
    Ok(JsValue::undefined())
}

fn navigation_open_browser(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let options = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(options) = options.as_object() else {
        return Err(crate::host::type_error(
            "navigation.openBrowser expects an options object",
        ));
    };
    let url = options
        .get(js_string!("url"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| crate::host::type_error("navigation.openBrowser requires a URL string"))?;
    let workspace_id = options
        .get(js_string!("workspaceId"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| crate::host::type_error("workspaceId is required."))?;
    let server_id = navigation_server(&options, context)?;
    if !url.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !rest
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .trim()
                .is_empty()
    }) {
        return Err(crate::host::type_error(
            "Only absolute HTTP(S) URLs are supported.",
        ));
    }
    let state = HostStateHandle::get(context)?;
    let shared = state.0.borrow().shared.clone();
    state
        .0
        .borrow()
        .host
        .validate_browser_request(&url, &workspace_id, server_id.as_deref())
        .map_err(crate::host::type_error)?;
    emit_event(
        &shared,
        PluginUiEvent::OpenBrowserRequested {
            url,
            workspace_id,
            server_id,
        },
    );
    Ok(JsValue::undefined())
}

fn initialize_contribution(
    module: &boa_engine::Module,
    entry_key: &str,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
    state: &HostStateHandle,
) -> Result<(), PluginError> {
    let namespace = module.namespace(context);
    let default = namespace
        .get(js_string!("default"), context)
        .map_err(|error| PluginError::ModuleEvaluation {
            module: entry_key.to_owned(),
            message: format!("failed to read default export: {error}"),
        })?;
    if default.is_undefined() {
        return Err(PluginError::MissingDefaultExport {
            module: entry_key.to_owned(),
        });
    }
    let Some(default_object) = default.as_object() else {
        return Err(PluginError::InvalidDefaultExport {
            module: entry_key.to_owned(),
            message: "default export is not callable".to_owned(),
        });
    };
    let Some(contribution) = JsFunction::from_object(default_object) else {
        return Err(PluginError::InvalidDefaultExport {
            module: entry_key.to_owned(),
            message: "default export is not callable".to_owned(),
        });
    };
    let client_context = create_client_context(context).map_err(|error| {
        js_error_as_plugin("client context", &error, contribution_validation_error)
    })?;
    let cleanup_value = contribution
        .call(&JsValue::undefined(), &[client_context.into()], context)
        .map_err(|error| {
            js_error_as_plugin("client contribution", &error, |message| {
                contribution_validation_error(format!("client contribution threw: {message}"))
            })
        })?;
    pump_jobs(context, executor, "client contribution")?;
    if cleanup_value.is_undefined() || cleanup_value.is_null() {
        return Err(PluginError::MissingCleanup);
    }
    let Some(cleanup_object) = cleanup_value.as_object() else {
        return Err(PluginError::InvalidCleanup {
            message: "client contribution did not return a function".to_owned(),
        });
    };
    let Some(cleanup) = JsFunction::from_object(cleanup_object) else {
        return Err(PluginError::InvalidCleanup {
            message: "client contribution did not return a function".to_owned(),
        });
    };
    let mut state = state.0.borrow_mut();
    state.cleanup = Some(cleanup);
    // A surface may be registered after the item that opens it, so check once setup is done.
    for item in state.legacy_sidebar_items.values() {
        if !state
            .screens
            .values()
            .any(|screen| screen.metadata.id == item.surface)
        {
            return Err(contribution_validation_error(format!(
                "Sidebar item {} references missing surface {}",
                item.id, item.surface
            )));
        }
    }
    Ok(())
}

fn load_link_evaluate(
    module: &boa_engine::Module,
    entry_key: &str,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
) -> Result<(), PluginError> {
    let load_promise = module.load(context);
    pump_jobs(context, executor, "module load")?;
    match load_promise.state() {
        PromiseState::Fulfilled(_) => {}
        PromiseState::Rejected(reason) => {
            return Err(classify_module_load_error(
                entry_key,
                describe_js_value(&reason, context),
            ));
        }
        PromiseState::Pending => {
            return Err(PluginError::ModuleLoad {
                module: entry_key.to_owned(),
                message: "module load promise remained pending after the job queue became idle"
                    .to_owned(),
            });
        }
    }
    module.link(context).map_err(|error| {
        js_error_as_plugin("module link", &error, |message| PluginError::ModuleLink {
            module: entry_key.to_owned(),
            message,
        })
    })?;
    let evaluation = module.evaluate(context).map_err(|error| {
        js_error_as_plugin("module evaluation", &error, |message| {
            module_evaluation_error(entry_key, message)
        })
    })?;
    pump_jobs(context, executor, "module evaluation")?;
    match evaluation.state() {
        PromiseState::Fulfilled(_) => Ok(()),
        PromiseState::Rejected(reason) => Err(module_evaluation_error(
            entry_key,
            describe_js_value(&reason, context),
        )),
        PromiseState::Pending => Err(PluginError::ModuleEvaluation {
            module: entry_key.to_owned(),
            message: "module evaluation promise remained pending after the job queue became idle"
                .to_owned(),
        }),
    }
}

fn settle_maybe_promise(
    value: JsValue,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
    phase: &str,
    rejection_error: impl FnOnce(String) -> PluginError,
) -> Result<JsValue, PluginError> {
    pump_jobs(context, executor, phase)?;
    let Some(object) = value.as_object() else {
        return Ok(value);
    };
    let Ok(promise) = JsPromise::from_object(object) else {
        return Ok(value);
    };
    match promise.state() {
        PromiseState::Fulfilled(value) => Ok(value),
        PromiseState::Rejected(reason) => Err(rejection_error(describe_js_value(&reason, context))),
        PromiseState::Pending => Err(PluginError::job(
            phase,
            "promise remained pending after the explicit job queue became idle",
        )),
    }
}

fn pump_jobs(
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
    phase: &str,
) -> Result<(), PluginError> {
    let result = executor.clone().run_jobs(context);
    if matches!(&result, Err(error) if error.as_engine().is_some()) {
        executor.clear();
    }
    result.map_err(|error| {
        js_error_as_plugin(phase, &error, |message| PluginError::job(phase, message))
    })
}

fn native_error_value(message: String, context: &mut Context) -> JsValue {
    let error: JsError = JsNativeError::error().with_message(message).into();
    error
        .into_opaque(context)
        .unwrap_or_else(|_| JsValue::from(js_string!("plugin host error")))
}

fn record_error(
    state: &HostStateHandle,
    kind: PluginUiDiagnosticKind,
    phase: &str,
    error: &PluginError,
) {
    let shared = state.0.borrow().shared.clone();
    emit_diagnostic(&shared, PluginUiDiagnostic::from_error(kind, phase, error));
}

fn stale_event_error(revision: u64, handler_id: u64) -> PluginError {
    PluginError::job(
        "UI event dispatch",
        format!("stale or unknown UI event handler {handler_id} at render revision {revision}"),
    )
}

fn runtime_limit_error(phase: impl Into<String>, error: &JsError) -> Option<PluginError> {
    let Some(EngineError::RuntimeLimit(limit)) = error.as_engine() else {
        return None;
    };
    let (limit_name, budget) = match *limit {
        RuntimeLimitError::LoopIteration => (
            "loopIteration",
            format!(
                "loop iteration budget of {PLUGIN_LOOP_ITERATION_LIMIT} iterations per Boa call frame"
            ),
        ),
        RuntimeLimitError::Recursion => (
            "recursion",
            format!("recursion budget of {PLUGIN_RECURSION_LIMIT} calls"),
        ),
        RuntimeLimitError::StackSize => (
            "stackSize",
            format!("stack size budget of {PLUGIN_STACK_SIZE_LIMIT} values"),
        ),
    };
    Some(PluginError::execution_limit(
        phase,
        limit_name,
        format!("{limit}; configured {budget}"),
    ))
}

fn js_error_as_plugin(
    phase: impl Into<String>,
    error: &JsError,
    fallback: impl FnOnce(String) -> PluginError,
) -> PluginError {
    runtime_limit_error(phase, error).unwrap_or_else(|| fallback(describe_js_error(error)))
}

fn unsupported_module_error(message: &str) -> Option<PluginError> {
    extract_quoted_after(message, "unsupported module ").map(|specifier| {
        PluginError::UnsupportedModule {
            specifier,
            message: message.to_owned(),
        }
    })
}

fn classify_module_load_error(entry_key: &str, message: String) -> PluginError {
    if let Some(error) = unsupported_module_error(&message) {
        return error;
    }
    if let Some(specifier) = extract_quoted_after(&message, "module resolution failed for ") {
        return PluginError::ModuleResolution {
            specifier,
            importer: Some(entry_key.to_owned()),
            message,
        };
    }
    PluginError::ModuleLoad {
        module: entry_key.to_owned(),
        message,
    }
}

fn extract_quoted_after(message: &str, prefix: &str) -> Option<String> {
    let rest = message.split_once(prefix)?.1;
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn module_evaluation_error(entry_key: &str, message: String) -> PluginError {
    unsupported_module_error(&message).unwrap_or_else(|| PluginError::ModuleEvaluation {
        module: entry_key.to_owned(),
        message,
    })
}

fn contribution_validation_error(message: String) -> PluginError {
    unsupported_module_error(&message).unwrap_or(PluginError::ContributionValidation { message })
}

pub(crate) fn describe_js_error(error: &JsError) -> String {
    error.to_string()
}

fn describe_js_value(value: &JsValue, context: &mut Context) -> String {
    if let Some(object) = value.as_object()
        && let Ok(message) = object.get(js_string!("message"), context)
        && let Some(message) = message.as_string()
    {
        return message.to_std_string_escaped();
    }
    value
        .to_string(context)
        .map(|string| string.to_std_string_escaped())
        .unwrap_or_else(|_| format!("{value:?}"))
}

// Match mounted controls by path and key. A changed button (including its
// visible text) gets fresh IDs. Always dispatch through the latest closure.
fn retain_control_ids(
    old: &NeutralNode,
    new: &mut NeutralNode,
    handlers: &mut BTreeMap<u64, JsFunction>,
) {
    let (
        NeutralNode::Element {
            component,
            key,
            children,
            events,
            props,
            accessibility_label,
            accessibility_role,
            style,
        },
        NeutralNode::Element {
            component: next,
            key: next_key,
            children: next_children,
            events: next_events,
            props: next_props,
            accessibility_label: next_label,
            accessibility_role: next_role,
            style: next_style,
        },
    ) = (old, new)
    else {
        return;
    };
    if component != next || key != next_key {
        return;
    }
    let next_keys: Vec<_> = next_children
        .iter()
        .map(|child| node_key(child).map(str::to_owned))
        .collect();
    for (index, after) in next_children.iter_mut().enumerate() {
        let key = &next_keys[index];
        let same = |before: &&NeutralNode| node_key(before) == key.as_deref();
        // A keyed child is the same one wherever it moves in the list. Nested lists are
        // flattened, so only a key that does not repeat tells.
        let moved = || {
            let once = key.is_some()
                && next_keys.iter().filter(|other| *other == key).count() == 1
                && children.iter().filter(same).count() == 1;
            children.iter().find(same).filter(|_| once)
        };
        if let Some(before) = children.get(index).filter(same).or_else(moved) {
            retain_control_ids(before, after, handlers);
        }
    }
    // A gesture, and the press that ends with it, runs on through the renders it causes,
    // whatever they change.
    let pans = events.contains_key(PAN_GESTURE_EVENT);
    // So does the press of a control that shows it is pressed.
    let live = [PRESSED_EVENT, FOCUSED_EVENT, HOVERED_EVENT]
        .iter()
        .any(|event| events.contains_key(*event));
    let same_props = || {
        let own = |props: &BTreeMap<String, serde_json::Value>| {
            let mut own = props.clone();
            own.retain(|name, _| !matches!(name.as_str(), "hoverStyle" | "pressStyle"));
            own
        };
        props == next_props || live && own(props) == own(next_props)
    };
    if events.is_empty()
        || !pans
            && (!same_props()
                || accessibility_label != next_label
                || accessibility_role != next_role
                || !live && (style != next_style || children != next_children))
    {
        return;
    }
    for name in events.keys() {
        retain_handler_id(name, events, next_events, handlers);
    }
}

fn node_key(node: &NeutralNode) -> Option<&str> {
    match node {
        NeutralNode::Element { key, .. } => key.as_deref(),
        _ => None,
    }
}

fn retain_handler_id(
    name: &str,
    old: &BTreeMap<String, u64>,
    new: &mut BTreeMap<String, u64>,
    handlers: &mut BTreeMap<u64, JsFunction>,
) {
    if let Some(previous) = old.get(name)
        && let Some(id) = new.get_mut(name)
        && let Some(callback) = handlers.remove(id)
    {
        *id = *previous;
        handlers.insert(*id, callback);
    }
}
