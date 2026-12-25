//! The client plugins of the hosts other than the manager.
//!
//! The plugins of each host run on their own panel supervisor and connections. What they tell
//! the UI passes [`told`], as the same plugin may run for several hosts.
use super::*;
use crate::state::{HostPluginUpdate, HostPluginsWanted, host_plugin_id};

pub(super) struct PluginHosts {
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
        connector: ComposerConnector,
        role: crate::live::WindowRole,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        Self {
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
            self.hosts.insert(server_id, host);
        }
    }

    pub(super) fn runs(&self, server_id: &str) -> bool {
        self.hosts.contains_key(server_id)
    }

    pub(super) fn send(&self, server_id: &str, command: PluginPanelCommand) {
        if let Some(host) = self.hosts.get(server_id) {
            let _ = host.commands.send(command);
        }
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

/// What another host's plugins may tell the UI: they draw rows of its agents and act for them,
/// but have no place of their own in the window.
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
        BridgeEvent::PluginComposerCall(call) => {
            let error = HostCallError::new("Composers are unavailable");
            call.reply.complete(Err(error));
            return None;
        }
        event @ (BridgeEvent::TimelineTransformed(_)
        | BridgeEvent::OpenPluginUrl(_)
        | BridgeEvent::OpenPluginAgent { .. }
        | BridgeEvent::OpenPluginWorkspace { .. }) => event,
        _ => return None,
    })
}

/// What a supervisor has to hear again when the host's connection comes back.
#[derive(Default)]
struct Kept {
    approvals: (BTreeSet<String>, bool),
    rows: crate::state::PluginRows,
}

impl Kept {
    fn note(&mut self, command: &PluginPanelCommand) {
        match command {
            PluginPanelCommand::SetPluginApprovals { allowed, bypass } => {
                self.approvals = (allowed.clone(), *bypass);
            }
            PluginPanelCommand::TimelineRows(rows) => self.rows = rows.clone(),
            _ => {}
        }
    }

    fn tell(&self, supervisor: &PluginPanelSupervisor) {
        // Their sidebar items are not shown, so they need not be drawn.
        supervisor.send(PluginPanelCommand::NavigationChanged {
            current_screen: None,
            sidebar_visible: false,
            hidden_items: Default::default(),
            sidebar_view: Default::default(),
        });
        let (allowed, bypass) = self.approvals.clone();
        supervisor.send(PluginPanelCommand::SetPluginApprovals { allowed, bypass });
        supervisor.send(PluginPanelCommand::TimelineRows(self.rows.clone()));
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
                    Some(command) => kept.note(&command),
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
                kept.note(&command);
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
