//! The client plugins of the manager and of the other hosts.
//!
//! The plugins of each host run on their own panel supervisor and connections. What those of
//! the other hosts tell the UI passes [`told`], as the same plugin may run for several hosts.
use super::*;
use paseo_plugin_ui::{PluginEntities, PluginHostSummary};

use crate::state::{HostPluginUpdate, HostPluginsWanted, host_plugin_id, split_host_plugin};

pub(super) struct PluginHosts {
    /// Runs the plugins of the manager.
    own: Option<PluginPanelSupervisor>,
    /// The host on display, when it is not the manager. Its plugins draw around its workspaces.
    displayed: Option<String>,
    /// What the UI shows, which a host that joins has not heard of.
    shown: Kept,
    labels: BTreeMap<String, String>,
    /// The manager and the hosts it connects to.
    configured: Vec<PluginHostSummary>,
    /// What plugins read of each host. All of them read all hosts (upstream
    /// `createPluginClientStateSource`).
    entities: BTreeMap<String, Arc<PluginEntities>>,
    hosts: BTreeMap<String, Host>,
    connector: ComposerConnector,
    role: crate::live::WindowRole,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    /// The rows that plugins draw, which a host that joins has not heard of.
    rows: crate::state::PluginRows,
}

struct Host {
    commands: tokio_mpsc::UnboundedSender<PluginPanelCommand>,
    approvals: (BTreeSet<String>, bool),
}

impl PluginHosts {
    pub(super) fn new(
        own: Option<PluginPanelSupervisor>,
        displayed: Option<String>,
        connector: ComposerConnector,
        role: crate::live::WindowRole,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        Self {
            own,
            displayed,
            shown: Kept::default(),
            labels: BTreeMap::new(),
            configured: Vec::new(),
            entities: BTreeMap::new(),
            hosts: BTreeMap::new(),
            connector,
            role,
            events,
            waker,
            rows: BTreeMap::new(),
        }
    }

    /// Runs the plugins of the hosts in `wanted`, and stops those of the others.
    pub(super) fn sync(&mut self, wanted: HostPluginsWanted) {
        self.hosts.retain(|id, _| wanted.approved.contains_key(id));
        let known = self.entities.len();
        let manager = &self.connector.manager_id;
        self.entities
            .retain(|id, _| id == manager || wanted.approved.contains_key(id));
        if self.entities.len() != known || self.configured != wanted.hosts {
            self.configured = wanted.hosts;
            self.tell_entities();
        }
        if self.labels != wanted.labels {
            self.labels = wanted.labels;
            if let Some(input) = self.shown.of(&WORKSPACE_INPUT) {
                self.tell_all(&input);
            }
        }
        for (server_id, approved) in wanted.approved {
            let approvals = (approved, wanted.bypass);
            if let Some(host) = self.hosts.get_mut(&server_id) {
                if host.approvals != approvals {
                    host.approvals = approvals;
                    host.approve();
                }
                continue;
            }
            let (commands, receiver) = tokio_mpsc::unbounded_channel();
            let connector = ComposerConnector {
                host: Some(server_id.clone()),
                plugin_host: Some(server_id.clone()),
                ..self.connector.clone()
            };
            let (events, waker) = told(&server_id, self.events.clone(), self.waker.clone());
            tokio::spawn(run(
                connector,
                server_id.clone(),
                self.role,
                events,
                waker,
                receiver,
            ));
            let host = Host {
                commands,
                approvals,
            };
            host.approve();
            let rows = PluginPanelCommand::TimelineRows(self.rows.clone());
            let _ = host.commands.send(rows);
            for command in self.shown.0.values() {
                if let Some(command) = self.for_host(command, Some(&server_id)) {
                    let _ = host.commands.send(command);
                }
            }
            self.hosts.insert(server_id, host);
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.hosts.clear();
        if let Some(mut own) = self.own.take() {
            own.shutdown(Duration::from_secs(1));
        }
    }

    /// Tells the plugins of the manager.
    pub(super) fn send_own(&self, command: PluginPanelCommand) {
        if let Some(own) = &self.own {
            own.send(command);
        }
    }

    /// Tells the plugins of `server_id`, or of the manager.
    pub(super) fn send(&self, server_id: Option<&str>, command: PluginPanelCommand) {
        match server_id.and_then(|id| self.hosts.get(id)) {
            Some(host) => {
                let _ = host.commands.send(command);
            }
            None if server_id.is_none_or(|id| id.is_empty() || id == self.connector.manager_id) => {
                self.send_own(command);
            }
            None => {}
        }
    }

    /// Tells the plugin that has `id` in the window.
    pub(super) fn send_to(&self, id: &str, command: impl FnOnce(String) -> PluginPanelCommand) {
        let (plugin, server) = split_host_plugin(id);
        self.send(server, command(plugin.to_owned()));
    }

    /// Tells the plugins what the UI shows: those of the displayed host all of it, and the
    /// others what is not about its workspaces.
    pub(super) fn show(&mut self, mut command: PluginPanelCommand) {
        if let PluginPanelCommand::ComposerChanged(mount) = &mut command
            && let Some(server) = mount.server_id.clone()
        {
            let host = Some(&*server).filter(|id| *id != self.connector.manager_id);
            own_pills(mount, host);
            return self.send(Some(&server), command);
        }
        if let PluginPanelCommand::DirectoryChanged { entities, .. } = &mut command
            && let Some(own) = entities
        {
            let displayed = self.displayed.as_ref();
            let displayed = displayed.unwrap_or(&self.connector.manager_id).clone();
            self.entities.insert(displayed, own.clone());
            *own = self.all_entities();
        }
        let of_workspaces = matches!(
            command,
            PluginPanelCommand::ComposerChanged(_) | PluginPanelCommand::FilePanelsChanged(_)
        );
        if of_workspaces && self.displayed.is_none() {
            return self.send_own(command);
        }
        self.tell_all(&command);
        self.shown.note(command);
    }

    /// Takes what plugins read of a host that is not displayed.
    pub(super) fn host_entities(&mut self, server_id: String, entities: Arc<PluginEntities>) {
        let manager = &self.connector.manager_id;
        if self.displayed.as_ref().unwrap_or(manager) == &server_id
            || self.entities.get(&server_id) == Some(&entities)
        {
            return;
        }
        self.entities.insert(server_id, entities);
        self.tell_entities();
    }

    /// The entities of all hosts, those of the manager first.
    fn all_entities(&self) -> Arc<PluginEntities> {
        let manager = &self.connector.manager_id;
        let others = self.entities.iter().filter(|(id, _)| *id != manager);
        let others = others.map(|(_, entities)| entities);
        let mut all = self.entities.get(manager).into_iter().chain(others);
        let mut every = all.next().cloned().unwrap_or_default();
        let first = Arc::make_mut(&mut every);
        first.hosts.clone_from(&self.configured);
        for other in all {
            first.workspaces.extend_from_slice(&other.workspaces);
            first.agents.extend_from_slice(&other.agents);
            first.projects.extend_from_slice(&other.projects);
        }
        every
    }

    /// Until the directory of the displayed host came, there is nothing to tell.
    fn tell_entities(&mut self) {
        let Some(mut directory) = self.shown.of(&DIRECTORY) else {
            return;
        };
        if let PluginPanelCommand::DirectoryChanged { entities, .. } = &mut directory {
            *entities = Some(self.all_entities());
        }
        self.tell_all(&directory);
        self.shown.note(directory);
    }

    fn tell_all(&self, command: &PluginPanelCommand) {
        if let Some(command) = self.for_host(command, None) {
            self.send_own(command);
        }
        for (id, host) in &self.hosts {
            if let Some(command) = self.for_host(command, Some(id)) {
                let _ = host.commands.send(command);
            }
        }
    }

    /// What the plugins of `host` hear of what the UI shows, under their own ids.
    fn for_host(
        &self,
        command: &PluginPanelCommand,
        host: Option<&str>,
    ) -> Option<PluginPanelCommand> {
        use PluginPanelCommand as Command;
        let displayed = host == self.displayed.as_deref();
        let own = |id: &str| own_id(id, host);
        let mut command = command.clone();
        match &mut command {
            Command::CompactChanged(_) => {}
            Command::NavigationChanged {
                current_screen,
                sidebar_view,
                ..
            } => {
                *current_screen = current_screen.take().and_then(|mut screen| {
                    screen.plugin_id = own(&screen.plugin_id)?;
                    Some(screen)
                });
                sidebar_view.drawn_by = match (sidebar_view.drawn_by.take(), host) {
                    (Some(owner), Some(host)) if owner == host => None,
                    (None, Some(_)) => Some(self.connector.manager_id.clone()),
                    (owner, _) => owner,
                };
            }
            Command::WorkspaceChanged {
                host_label,
                workspace_id,
                workspace_name,
                open_panels,
                ..
            } => {
                let panels = std::mem::take(open_panels).into_iter();
                let panels = panels.filter(|(_, _, place)| displayed || place == "settings");
                *open_panels = panels
                    .filter_map(|(plugin, target, place)| Some((own(&plugin)?, target, place)))
                    .collect();
                if !displayed {
                    let id = host.unwrap_or(&self.connector.manager_id);
                    *host_label = self.labels.get(id).cloned().unwrap_or_default();
                    workspace_id.clear();
                    workspace_name.clear();
                }
            }
            Command::DirectoryChanged {
                panel_workspaces,
                workspace_ids,
                entities,
            } if !displayed => {
                entities.as_ref()?;
                panel_workspaces.clear();
                workspace_ids.clear();
            }
            _ if !displayed => return None,
            Command::ComposerChanged(mount) => own_pills(mount, host),
            Command::FilePanelsChanged(mounts) => {
                mounts.panels.retain_mut(|panel| {
                    let id = own(&panel.plugin_id);
                    id.map(|id| panel.plugin_id = id).is_some()
                });
            }
            _ => {}
        }
        Some(command)
    }

    pub(super) fn show_rows(&mut self, rows: crate::state::PluginRows) {
        if self.rows == rows {
            return;
        }
        for (id, host) in &self.hosts {
            let own = rows
                .iter()
                .chain(&self.rows)
                .any(|(key, _)| key.server == *id);
            if own {
                let _ = host
                    .commands
                    .send(PluginPanelCommand::TimelineRows(rows.clone()));
            }
        }
        self.rows = rows;
    }
}

/// The id that a plugin of `host` has there.
fn own_id(id: &str, host: Option<&str>) -> Option<String> {
    let (plugin, server) = split_host_plugin(id);
    (server == host).then(|| plugin.to_owned())
}

fn own_pills(mount: &mut crate::plugin_composer::ComposerMount, host: Option<&str>) {
    for open in [&mut mount.popover, &mut mount.menu] {
        *open = open
            .take()
            .and_then(|(plugin, surface)| Some((own_id(&plugin, host)?, surface)));
    }
}

impl Host {
    fn approve(&self) {
        let (allowed, bypass) = self.approvals.clone();
        let _ = self
            .commands
            .send(PluginPanelCommand::SetPluginApprovals { allowed, bypass });
    }
}

/// Where the supervisor of `server_id` sends its events, and the waker that hands them on to the
/// UI under that host's name.
fn told(
    server_id: &str,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
) -> (Sender<BridgeEvent>, BridgeWaker) {
    let (sender, receiver) = std::sync::mpsc::channel();
    let receiver = Mutex::new(receiver);
    let server_id = server_id.to_owned();
    let hand_on = move || {
        let receiver = receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for event in receiver.try_iter() {
            if let Some(event) = named(&server_id, event) {
                emit(&events, &waker, event);
            }
        }
    };
    (sender, Arc::new(hand_on))
}

/// What another host's plugins may tell the UI, under the ids they have in the window.
fn named(server_id: &str, event: BridgeEvent) -> Option<BridgeEvent> {
    let update = |update| BridgeEvent::HostPlugins {
        server_id: server_id.to_owned(),
        update,
    };
    Some(match event {
        event @ BridgeEvent::HostPlugins { .. } => event,
        BridgeEvent::PluginPanelsUpdated { plugins } => update(HostPluginUpdate::Drawn(plugins)),
        BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(clients)) => {
            update(HostPluginUpdate::Clients(clients))
        }
        BridgeEvent::PluginToast { plugin_id, toast } => BridgeEvent::PluginToast {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            toast,
        },
        BridgeEvent::PluginHtmlFramePost {
            plugin_id,
            frame,
            text,
        } => BridgeEvent::PluginHtmlFramePost {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            frame,
            text,
        },
        BridgeEvent::PluginComposerCall(mut call) => {
            call.plugin_id = host_plugin_id(server_id, &call.plugin_id);
            BridgeEvent::PluginComposerCall(call)
        }
        BridgeEvent::PluginComposer(mut event) => {
            if let crate::plugin_composer::PluginComposerEvent::Popover { plugin_id, .. } =
                &mut event
            {
                *plugin_id = host_plugin_id(server_id, plugin_id);
            }
            BridgeEvent::PluginComposer(event)
        }
        BridgeEvent::PluginFileTab(mut update) => {
            update.plugin_id = host_plugin_id(server_id, &update.plugin_id);
            BridgeEvent::PluginFileTab(update)
        }
        BridgeEvent::OpenPluginSettings {
            plugin_id,
            screen_id,
        } => BridgeEvent::OpenPluginSettings {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            screen_id,
        },
        BridgeEvent::OpenPluginScreen(mut route) => {
            route.plugin_id = host_plugin_id(server_id, &route.plugin_id);
            BridgeEvent::OpenPluginScreen(route)
        }
        BridgeEvent::PluginNotificationOpened {
            plugin_id,
            notification_id,
            handled,
        } => BridgeEvent::PluginNotificationOpened {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            notification_id,
            handled,
        },
        BridgeEvent::OpenPluginPanel {
            plugin_id,
            panel_id,
            workspace_id,
            agent_id,
            agent_panel,
            location,
        } => BridgeEvent::OpenPluginPanel {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            panel_id,
            workspace_id,
            agent_id,
            agent_panel,
            location,
        },
        BridgeEvent::OpenPluginBrowser {
            plugin_id,
            url,
            workspace_id,
            server_id: target,
        } => BridgeEvent::OpenPluginBrowser {
            plugin_id: host_plugin_id(server_id, &plugin_id),
            url,
            workspace_id,
            server_id: target,
        },
        event @ (BridgeEvent::TimelineTransformed(_)
        | BridgeEvent::PluginActionDeclined(_)
        | BridgeEvent::PluginSidebarView(_)
        | BridgeEvent::OpenPluginUrl(_)
        | BridgeEvent::OpenPluginAgent { .. }
        | BridgeEvent::OpenPluginWorkspace { .. }) => event,
        _ => return None,
    })
}

const DIRECTORY: u8 = 3;
const WORKSPACE_INPUT: u8 = 4;

/// The last command of each kind that tells a state, which a supervisor has to hear again when
/// it starts late or anew.
#[derive(Default)]
struct Kept(BTreeMap<u8, PluginPanelCommand>);

impl Kept {
    fn of(&self, kind: &u8) -> Option<PluginPanelCommand> {
        self.0.get(kind).cloned()
    }

    fn note(&mut self, mut command: PluginPanelCommand) {
        use PluginPanelCommand as Command;
        let kind = match &command {
            Command::NavigationChanged { .. } => 0,
            Command::CompactChanged(_) => 1,
            Command::SetPluginApprovals { .. } => 2,
            Command::DirectoryChanged { .. } => DIRECTORY,
            Command::WorkspaceChanged { .. } => WORKSPACE_INPUT,
            Command::ComposerChanged(_) => 5,
            Command::FilePanelsChanged(_) => 6,
            Command::TimelineRows(_) => 7,
            _ => return,
        };
        if let Command::DirectoryChanged { entities, .. } = &mut command
            && entities.is_none()
            && let Some(Command::DirectoryChanged { entities: last, .. }) = self.0.get_mut(&kind)
        {
            *entities = last.take();
        }
        self.0.insert(kind, command);
    }

    fn tell(&self, supervisor: &PluginPanelSupervisor) {
        for command in self.0.values() {
            supervisor.send(command.clone());
        }
    }
}

/// Keeps the plugins of one host running until its commands end.
async fn run(
    connector: ComposerConnector,
    server_id: String,
    role: crate::live::WindowRole,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    mut commands: tokio_mpsc::UnboundedReceiver<PluginPanelCommand>,
) {
    let mut kept = Kept::default();
    let mut backoff = AUXILIARY_RECONNECT_INITIAL;
    loop {
        if let Ok(client) = host_dedicated_client(&connector, &server_id).await
            && let Ok(control) = host_dedicated_client(&connector, &server_id).await
        {
            let since = time::Instant::now();
            let (control_commands, control_receiver) = tokio_mpsc::channel(16);
            let supervisor = PluginPanelSupervisor::spawn(
                control_commands.clone(),
                events.clone(),
                waker.clone(),
                &connector.home,
                &server_id,
                role,
                connector.lang.clone(),
                plugin_timelines::spawn(connector.clone()),
            );
            let Ok(supervisor) = supervisor else {
                return;
            };
            let (control_events, replies) = tokio_mpsc::channel(16);
            let control = tokio::spawn(control_loop(
                control,
                connector.clone(),
                control_receiver,
                control_events,
            ));
            kept.tell(&supervisor);
            let list = |plugins: &[PluginInstallation]| {
                let names = plugins.iter().map(|p| (p.id.clone(), p.title.clone()));
                let event = BridgeEvent::HostPlugins {
                    server_id: server_id.clone(),
                    update: HostPluginUpdate::Installed(names.collect()),
                };
                emit(&events, &waker, event);
            };
            let (ended, supervisor) = serve(
                client,
                supervisor,
                &control_commands,
                replies,
                &mut commands,
                &mut kept,
                list,
            )
            .await;
            control.abort();
            // The plugins may take a moment to clean up.
            tokio::task::spawn_blocking(move || drop(supervisor));
            if ended {
                return;
            }
            let plugins = Vec::new();
            emit(
                &events,
                &waker,
                BridgeEvent::PluginPanelsUpdated { plugins },
            );
            if since.elapsed() > AUXILIARY_RECONNECT_MAX {
                backoff = AUXILIARY_RECONNECT_INITIAL;
            }
        }
        let timer = time::sleep(backoff);
        tokio::pin!(timer);
        loop {
            tokio::select! {
                _ = &mut timer => break,
                command = commands.recv() => match command {
                    Some(command) => kept.note(command),
                    None => return,
                },
            }
        }
        backoff = (backoff * 2).min(AUXILIARY_RECONNECT_MAX);
    }
}

/// Feeds the supervisor until the host's connection is lost, or its commands end (`true`).
async fn serve(
    mut client: DaemonClient,
    supervisor: PluginPanelSupervisor,
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    mut replies: tokio_mpsc::Receiver<ControlEvent>,
    commands: &mut tokio_mpsc::UnboundedReceiver<PluginPanelCommand>,
    kept: &mut Kept,
    list: impl Fn(&[PluginInstallation]),
) -> (bool, PluginPanelSupervisor) {
    // A legacy host sends its statuses without being asked.
    let observed = client.observe_events(&MANAGER_STATUS_EVENTS, None).await;
    if matches!(&observed, Err(error) if !matches!(error, paseo_client::ClientError::Rpc { .. })) {
        return (false, supervisor);
    }
    let mut starting = Some(InitialPluginSync::new());
    let mut list_due = true;
    loop {
        tokio::select! {
            permit = control_commands.reserve(), if list_due => {
                let Ok(permit) = permit else {
                    return (false, supervisor);
                };
                permit.send(ControlCommand::ListPlugins);
                list_due = false;
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    return (true, supervisor);
                };
                kept.note(command.clone());
                supervisor.send(command);
            }
            reply = replies.recv() => match reply {
                Some(ControlEvent::PluginsListed { plugins }) => {
                    let delay = plugins
                        .iter()
                        .any(enabled_plugin_may_be_starting)
                        .then(|| starting.as_mut()?.next_retry_delay())
                        .flatten();
                    if let Some(delay) = delay {
                        schedule_initial_plugin_list_retry(control_commands, delay);
                        continue;
                    }
                    starting = None;
                    let plugins: Vec<_> = plugins.into_iter().map(plugin_installation).collect();
                    list(&plugins);
                    supervisor.send(PluginPanelCommand::PluginsReplaced(plugins));
                }
                Some(ControlEvent::PluginCatalogLoaded { plugins }) => {
                    supervisor.send(PluginPanelCommand::CatalogLoaded(plugins));
                }
                Some(ControlEvent::PluginCatalogFailed { code, message }) => {
                    supervisor.send(PluginPanelCommand::CatalogFailed { code, message });
                }
                Some(ControlEvent::ControlClosed) | None => return (false, supervisor),
                Some(_) => {}
            },
            message = client.next_session_message() => match message {
                Ok(SessionOutboundMessage::OtherStatus { payload }) => {
                    if let Some(command) = plugin_settings_changed_command(&payload) {
                        supervisor.send(command);
                    }
                    list_due |= matches!(
                        payload.status.as_str(),
                        "plugin_catalog_changed" | "daemon_config_changed"
                    );
                }
                Ok(_) => {}
                Err(_) => return (false, supervisor),
            },
        }
    }
}
