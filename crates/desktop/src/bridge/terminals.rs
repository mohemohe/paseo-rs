//! Workspace terminals on the selected workspace's host (upstream `useWorkspaceTerminals`
//! and `TerminalStreamController`).
//!
//! One dedicated connection per host carries the selected workspace's terminal list subscription
//! and every open terminal stream on that host, so stream frames arrive in wire order with the
//! list updates. When switching to a workspace on another connected host, the terminal task
//! opens a routed connection to that host.
use super::*;
use paseo_client::{ClientError, CreateTerminalOptions, TerminalStreamEvent, TerminalStreamRouter};
use paseo_protocol::{
    SubscribeTerminalResponsePayload, TerminalClientMessage, TerminalDefaultColors,
    TerminalListItem, TerminalRestoreMode, TerminalRestoreOptions, TerminalSize,
    TerminalSizeIntent, WSOutboundMessage,
};

/// Lines of history a visible-snapshot restore carries (upstream `scrollbackLines`).
const RESTORE_SCROLLBACK_LINES: u64 = 10_000;

#[derive(Clone, Debug, PartialEq)]
pub enum TerminalCommand {
    /// Lists the workspace's terminals and follows `terminals_changed` (replacing any
    /// previous workspace).
    Watch {
        server_id: Option<String>,
        workspace_id: String,
        cwd: String,
    },
    Unwatch,
    Create {
        server_id: Option<String>,
        workspace_id: String,
        cwd: String,
        name: Option<String>,
        command: Option<String>,
        args: Option<Vec<String>>,
        default_colors: Option<TerminalDefaultColors>,
        size: Option<(u16, u16)>,
    },
    /// Streams a terminal. A known size is claimed first, so the replay is drawn at it.
    Subscribe {
        terminal_id: String,
        size: Option<(u16, u16)>,
    },
    Unsubscribe {
        terminal_id: String,
    },
    Input {
        terminal_id: String,
        data: String,
    },
    /// A `resize` with explicit ownership intent (`claim` or `update`).
    Resize {
        terminal_id: String,
        rows: u16,
        cols: u16,
        intent: TerminalSizeIntent,
    },
    /// Updates the terminal's OSC query palette with explicit ownership intent.
    Palette {
        terminal_id: String,
        default_colors: TerminalDefaultColors,
        intent: TerminalSizeIntent,
    },
    Rename {
        terminal_id: String,
        title: String,
    },
    Kill {
        terminal_id: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum TerminalEvent {
    Listed {
        workspace_id: String,
        terminals: Vec<TerminalListItem>,
    },
    Created {
        workspace_id: String,
        result: Result<TerminalListItem, String>,
    },
    Subscribed {
        terminal_id: String,
        result: Result<(), String>,
    },
    Stream {
        terminal_id: String,
        event: TerminalStreamEvent,
    },
    RenameFailed {
        terminal_id: String,
        error: String,
    },
    Exited {
        terminal_id: String,
    },
    /// The terminal connection ended; every subscription on it is gone.
    Disconnected(String),
}

type Emit = Arc<dyn Fn(TerminalEvent) + Send + Sync>;

/// Owns the terminal connection task of one connected session.
pub(super) struct Terminals {
    connector: ComposerConnector,
    emit: Emit,
    host: Option<String>,
    task: Option<(
        tokio_mpsc::UnboundedSender<TerminalCommand>,
        tokio::task::JoinHandle<()>,
    )>,
}

impl Terminals {
    pub(super) fn new(
        connector: ComposerConnector,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        let host = connector.host.clone();
        Self {
            connector,
            emit: Arc::new(move |event| {
                let _ = emit(&events, &waker, BridgeEvent::Terminal(event));
            }),
            host,
            task: None,
        }
    }

    pub(super) fn command(&mut self, command: TerminalCommand) {
        let target_host = match &command {
            TerminalCommand::Watch { server_id, .. }
            | TerminalCommand::Create { server_id, .. } => {
                Some(server_id.clone().or_else(|| self.connector.host.clone()))
            }
            _ => None,
        };
        if let Some(target_host) = target_host
            && target_host != self.host
        {
            if let Some((_, task)) = self.task.take() {
                task.abort();
            }
            self.host = target_host;
        }
        let live = self
            .task
            .as_ref()
            .filter(|(_, task)| !task.is_finished())
            .map(|(queue, _)| queue);
        let command = match live {
            Some(queue) => match queue.send(command) {
                Ok(()) => return,
                Err(error) => error.0,
            },
            None => command,
        };
        // Nothing to release without a connection.
        if matches!(
            command,
            TerminalCommand::Unwatch | TerminalCommand::Unsubscribe { .. }
        ) {
            return;
        }
        let (queue, commands) = tokio_mpsc::unbounded_channel();
        let _ = queue.send(command);
        let task = tokio::spawn(run(
            self.connector.clone(),
            self.host.clone(),
            commands,
            self.emit.clone(),
        ));
        self.task = Some((queue, task));
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        if let Some((_, task)) = self.task.take() {
            task.abort();
        }
    }
}

/// A command that cannot reach a host: creations fail, the rest are dropped.
pub(super) fn disconnected_event(lang: Lang, command: TerminalCommand) -> Option<TerminalEvent> {
    match command {
        TerminalCommand::Create { workspace_id, .. } => Some(TerminalEvent::Created {
            workspace_id,
            result: Err(tr(lang, "ホストが接続されていません").into()),
        }),
        _ => None,
    }
}

struct Watched {
    workspace_id: String,
    cwd: String,
    subscription_id: Option<String>,
}

struct Connection {
    client: DaemonClient,
    lang: Lang,
    router: TerminalStreamRouter,
    watched: Option<Watched>,
    /// Owned subscription ids of the streamed terminals (`None` on a legacy host).
    streams: HashMap<String, Option<String>>,
}

async fn run(
    connector: ComposerConnector,
    host: Option<String>,
    mut commands: tokio_mpsc::UnboundedReceiver<TerminalCommand>,
    emit: Emit,
) {
    let lang = connector.lang.get();
    let client = match connector.connect_host(host.as_deref()).await {
        Ok(client) => client,
        Err(error) => {
            // Fail the queued creations, so their menus do not wait forever.
            while let Ok(command) = commands.try_recv() {
                if let Some(event) = disconnected_event(lang, command) {
                    emit(event);
                }
            }
            emit(TerminalEvent::Disconnected(connected_host_error(
                lang, error,
            )));
            return;
        }
    };
    let mut connection = Connection {
        client,
        lang,
        router: TerminalStreamRouter::default(),
        watched: None,
        streams: HashMap::new(),
    };
    let reason = loop {
        enum Step {
            Command(Option<TerminalCommand>),
            Frame(Result<Option<WSOutboundMessage>, ClientError>),
        }
        let step = tokio::select! {
            biased;
            command = commands.recv() => Step::Command(command),
            frame = connection.client.next_frame() => Step::Frame(frame),
        };
        let result = match step {
            Step::Command(None) => break None,
            Step::Command(Some(command)) => connection.command(command, &emit).await,
            Step::Frame(Ok(Some(WSOutboundMessage::Session { message }))) => {
                connection.message(message, &emit);
                Ok(())
            }
            Step::Frame(Ok(_)) => Ok(()),
            // An unrelated request's error reply does not end the connection.
            Step::Frame(Err(ClientError::Rpc { .. })) => Ok(()),
            Step::Frame(Err(error)) => Err(error),
        };
        connection.deliver_frames(&emit);
        if let Err(error) = result {
            break Some(connected_host_error(lang, error));
        }
    };
    connection.client.close().await;
    if let Some(reason) = reason {
        emit(TerminalEvent::Disconnected(reason));
    }
}

impl Connection {
    fn deliver_frames(&mut self, emit: &Emit) {
        for chunk in self.client.take_terminal_frames() {
            for (terminal_id, event) in self.router.route(chunk) {
                emit(TerminalEvent::Stream { terminal_id, event });
            }
        }
    }

    /// Runs one command. Only a broken connection is an error; a refused request is reported
    /// to the UI.
    async fn command(&mut self, command: TerminalCommand, emit: &Emit) -> Result<(), ClientError> {
        match command {
            TerminalCommand::Watch {
                server_id: _,
                workspace_id,
                cwd,
            } => {
                self.unwatch().await?;
                match self
                    .client
                    .observe_terminals(Some(&cwd), Some(&workspace_id))
                    .await
                {
                    Ok(observed) => {
                        emit(TerminalEvent::Listed {
                            workspace_id: workspace_id.clone(),
                            terminals: observed.snapshot.terminals,
                        });
                        self.watched = Some(Watched {
                            workspace_id,
                            cwd,
                            subscription_id: observed.subscription_id,
                        });
                    }
                    Err(ClientError::Rpc { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            TerminalCommand::Unwatch => self.unwatch().await?,
            TerminalCommand::Create {
                server_id: _,
                workspace_id,
                cwd,
                name,
                command,
                args,
                default_colors,
                size,
            } => {
                let options = CreateTerminalOptions {
                    cwd,
                    workspace_id: Some(workspace_id.clone()),
                    name,
                    command,
                    args,
                    default_colors,
                    size: size.map(|(rows, cols)| TerminalSize {
                        rows: rows.into(),
                        cols: cols.into(),
                    }),
                };
                let result = match self.client.create_terminal(options).await {
                    Ok(payload) => {
                        match (payload.terminal.into_option(), payload.error.into_option()) {
                            (Some(terminal), _) => Ok(TerminalListItem::from(terminal)),
                            (None, Some(error)) => Err(error),
                            (None, None) => {
                                Err(tr(self.lang, "ターミナルを作成できませんでした").into())
                            }
                        }
                    }
                    Err(ClientError::Rpc { message, .. }) => Err(message),
                    Err(error) => {
                        emit(TerminalEvent::Created {
                            workspace_id,
                            result: Err(tr(self.lang, "ホストとの接続が切断されました").into()),
                        });
                        return Err(error);
                    }
                };
                emit(TerminalEvent::Created {
                    workspace_id,
                    result,
                });
            }
            TerminalCommand::Subscribe { terminal_id, size } => {
                if self.streams.contains_key(&terminal_id) {
                    return Ok(());
                }
                if let Some((rows, cols)) = size {
                    self.resize(&terminal_id, rows, cols, TerminalSizeIntent::Claim)
                        .await?;
                }
                let restore = self.client.supports_terminal_restore_modes().then_some(
                    TerminalRestoreOptions {
                        mode: TerminalRestoreMode::VisibleSnapshot,
                        scrollback_lines: Some(RESTORE_SCROLLBACK_LINES),
                        size: None,
                    },
                );
                let result = match self.client.subscribe_terminal(&terminal_id, restore).await {
                    Ok(SubscribeTerminalResponsePayload::Success(success)) => {
                        self.router.attach(success.slot, terminal_id.clone());
                        self.streams
                            .insert(terminal_id.clone(), success.subscription_id);
                        Ok(())
                    }
                    Ok(SubscribeTerminalResponsePayload::Failure(failure)) => Err(failure.error),
                    Err(ClientError::Rpc { message, .. }) => Err(message),
                    Err(error) => return Err(error),
                };
                emit(TerminalEvent::Subscribed {
                    terminal_id,
                    result,
                });
            }
            TerminalCommand::Unsubscribe { terminal_id } => {
                self.router.detach(&terminal_id);
                if let Some(subscription_id) = self.streams.remove(&terminal_id) {
                    match self
                        .client
                        .unsubscribe_terminal(&terminal_id, subscription_id.as_deref())
                        .await
                    {
                        Ok(()) | Err(ClientError::Rpc { .. }) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            TerminalCommand::Input { terminal_id, data } => {
                self.client
                    .send_terminal_input(&terminal_id, TerminalClientMessage::Input { data })
                    .await?;
            }
            TerminalCommand::Resize {
                terminal_id,
                rows,
                cols,
                intent,
            } => self.resize(&terminal_id, rows, cols, intent).await?,
            TerminalCommand::Palette {
                terminal_id,
                default_colors,
                intent,
            } => {
                self.client
                    .send_terminal_input(
                        &terminal_id,
                        TerminalClientMessage::Palette {
                            default_colors,
                            intent: Some(intent),
                        },
                    )
                    .await?;
            }
            TerminalCommand::Rename { terminal_id, title } => {
                match self.client.rename_terminal(&terminal_id, &title).await {
                    Ok(reply) if !reply.success => {
                        let error = reply
                            .error
                            .into_option()
                            .unwrap_or_else(|| tr(self.lang, "名前を変更できませんでした").into());
                        emit(TerminalEvent::RenameFailed { terminal_id, error });
                    }
                    Ok(_) => {}
                    Err(ClientError::Rpc { message, .. }) => {
                        emit(TerminalEvent::RenameFailed {
                            terminal_id,
                            error: message,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            TerminalCommand::Kill { terminal_id } => {
                self.router.detach(&terminal_id);
                self.streams.remove(&terminal_id);
                match self.client.kill_terminal(&terminal_id).await {
                    Ok(_) | Err(ClientError::Rpc { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    async fn resize(
        &mut self,
        terminal_id: &str,
        rows: u16,
        cols: u16,
        intent: TerminalSizeIntent,
    ) -> Result<(), ClientError> {
        self.client
            .send_terminal_input(
                terminal_id,
                TerminalClientMessage::Resize {
                    rows: rows.into(),
                    cols: cols.into(),
                    intent: Some(intent),
                },
            )
            .await
    }

    async fn unwatch(&mut self) -> Result<(), ClientError> {
        let Some(watched) = self.watched.take() else {
            return Ok(());
        };
        match self
            .client
            .unobserve_terminals(
                watched.subscription_id.as_deref(),
                &watched.cwd,
                Some(&watched.workspace_id),
            )
            .await
        {
            Ok(()) | Err(ClientError::Rpc { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn message(&mut self, message: SessionOutboundMessage, emit: &Emit) {
        match message {
            SessionOutboundMessage::TerminalsChanged { payload } => {
                let Some(watched) = &self.watched else {
                    return;
                };
                let ours = match (&watched.subscription_id, &payload.subscription_id) {
                    (Some(ours), Some(theirs)) => ours == theirs,
                    (Some(_), None) => false,
                    // A legacy host tags updates with the directory only.
                    (None, _) => payload.cwd.as_deref() == Some(watched.cwd.as_str()),
                };
                if ours {
                    emit(TerminalEvent::Listed {
                        workspace_id: watched.workspace_id.clone(),
                        terminals: payload.terminals,
                    });
                }
            }
            SessionOutboundMessage::TerminalStreamExit { payload }
                if self.streams.remove(&payload.terminal_id).is_some() =>
            {
                self.router.detach(&payload.terminal_id);
                emit(TerminalEvent::Exited {
                    terminal_id: payload.terminal_id,
                });
            }
            _ => {}
        }
    }
}
