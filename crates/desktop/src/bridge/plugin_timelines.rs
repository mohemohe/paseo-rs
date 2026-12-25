//! Agent timelines read and streamed by client plugins (`paseo.agents.ref(id).timeline`), and the
//! host's terminals (`useTerminals`).
//!
//! A plugin may watch every agent, so all of them share one connection to the displayed host,
//! opened on first use, with one subscription per watched agent. Like the SDK, a stream survives
//! a lost connection: the watcher is told `subscription_restored` and reads what it missed.
use super::*;
use paseo_client::ClientError;
use paseo_plugin_ui::{HostCompletion, RpcEventSink};
use paseo_protocol::FetchAgentTimelineRequestPayload;
use serde_json::json;

pub(super) const RECONNECT_DELAY: Duration = Duration::from_secs(3);

pub(crate) enum PluginTimelineCommand {
    Subscribe {
        operation_id: u64,
        agent_id: String,
        events: RpcEventSink,
    },
    Cancel {
        operation_id: u64,
    },
    Fetch {
        agent_id: String,
        /// The SDK's `timeline.refetch` options.
        options: Value,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    },
    /// Reports the terminals of the host, and of `others`, from now on.
    ObserveTerminals {
        others: BTreeSet<String>,
        commands: Sender<PluginPanelCommand>,
    },
    /// Nothing shows them anymore.
    ForgetTerminals,
    /// Files have a connection of their own: a large one would hold up the streams.
    File(PluginFileCommand),
    /// Plugin requests can take minutes, so they have a connection of their own too.
    Session(PluginSessionCommand),
    /// Connects to another host for a plugin (`paseo.hosts.client`), until it is cancelled.
    Connect {
        operation_id: u64,
        server_id: String,
        events: RpcEventSink,
    },
    /// A command for the host of a [`Self::Connect`], named by its operation.
    Host(u64, Box<PluginTimelineCommand>),
}

/// Another host a plugin connected to: its commands, and who hears when it is released.
struct Host {
    commands: tokio_mpsc::UnboundedSender<PluginTimelineCommand>,
    events: RpcEventSink,
}

impl PluginTimelineCommand {
    /// Tells whoever waits for the command that nothing will come of it.
    pub(crate) fn refuse(self, error: &str) {
        let failed = || Err(HostCallError::new(error));
        match self {
            Self::Subscribe { events, .. }
            | Self::Connect { events, .. }
            | Self::File(PluginFileCommand::Watch { events, .. })
            | Self::Session(
                PluginSessionCommand::Subscribe { events, .. }
                | PluginSessionCommand::Connect { events },
            ) => events.send(RpcSubscriptionEvent::Closed(Some(error.to_owned()))),
            Self::Fetch { completion, .. }
            | Self::File(PluginFileCommand::Request { completion, .. })
            | Self::Session(
                PluginSessionCommand::Request { completion, .. }
                | PluginSessionCommand::Send { completion, .. }
                | PluginSessionCommand::Info { completion },
            ) => completion.complete(failed()),
            Self::Host(_, command) => command.refuse(error),
            Self::ObserveTerminals { .. }
            | Self::ForgetTerminals
            | Self::Cancel { .. }
            | Self::File(PluginFileCommand::Cancel { .. })
            | Self::Session(PluginSessionCommand::Cancel { .. }) => {}
        }
    }
}

struct Stream {
    agent_id: String,
    events: RpcEventSink,
    ready: bool,
}

impl Stream {
    fn send(&self, payload: Value) {
        self.events
            .send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(payload))));
    }
}

struct Timelines {
    connector: ComposerConnector,
    client: Option<DaemonClient>,
    streams: BTreeMap<u64, Stream>,
    /// The agents this connection subscribed to, with the host-assigned id on an owned one.
    subscribed: BTreeMap<String, Option<String>>,
    /// A connection with live streams was lost, so their next one is a restoration.
    restoring: bool,
    terminals: Option<Sender<PluginPanelCommand>>,
    /// This connection's terminal subscription, with its host-assigned id on an owned one.
    terminals_subscription: Option<Option<String>>,
    /// The connections to the other hosts whose terminals are reported.
    terminal_hosts: BTreeMap<String, tokio_mpsc::UnboundedSender<PluginTimelineCommand>>,
    /// Started when a plugin first opens a file.
    files: Option<tokio_mpsc::UnboundedSender<PluginFileCommand>>,
    /// Started when a plugin first uses `client.paseo`.
    session: Option<tokio_mpsc::UnboundedSender<PluginSessionCommand>>,
    hosts: BTreeMap<u64, Host>,
}

pub(super) fn spawn(
    connector: ComposerConnector,
) -> tokio_mpsc::UnboundedSender<PluginTimelineCommand> {
    let (sender, commands) = tokio_mpsc::unbounded_channel();
    tokio::spawn(
        Timelines {
            connector,
            client: None,
            streams: BTreeMap::new(),
            subscribed: BTreeMap::new(),
            restoring: false,
            terminals: None,
            terminals_subscription: None,
            terminal_hosts: BTreeMap::new(),
            files: None,
            session: None,
            hosts: BTreeMap::new(),
        }
        .run(commands),
    );
    sender
}

impl Timelines {
    async fn run(mut self, mut commands: tokio_mpsc::UnboundedReceiver<PluginTimelineCommand>) {
        loop {
            let waiting =
                self.client.is_none() && (!self.streams.is_empty() || self.terminals.is_some());
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(command) => self.handle(command).await,
                    None => break,
                },
                message = next_message(&mut self.client) => match message {
                    Ok(message) => self.deliver(message),
                    // An answer to a request nobody waits for any more.
                    Err(ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }) => {}
                    Err(_) => self.disconnect(),
                },
                _ = time::sleep(RECONNECT_DELAY), if waiting => {
                    if self.connect().await.is_ok() {
                        self.subscribe_missing().await;
                    }
                }
            }
        }
        if let Some(client) = self.client.take() {
            client.close().await;
        }
    }

    async fn handle(&mut self, command: PluginTimelineCommand) {
        match command {
            PluginTimelineCommand::Subscribe {
                operation_id,
                agent_id,
                events,
            } => {
                let stream = Stream {
                    agent_id,
                    events,
                    ready: false,
                };
                self.streams.insert(operation_id, stream);
                if self.client.is_some() || self.connect().await.is_ok() {
                    self.subscribe_missing().await;
                }
            }
            PluginTimelineCommand::ObserveTerminals { others, commands } => {
                self.terminal_hosts.retain(|id, _| others.contains(id));
                for id in others {
                    if self.terminal_hosts.contains_key(&id) {
                        continue;
                    }
                    let host = spawn(ComposerConnector {
                        host: Some(id.clone()),
                        ..self.connector.clone()
                    });
                    let _ = host.send(PluginTimelineCommand::ObserveTerminals {
                        others: BTreeSet::new(),
                        commands: commands.clone(),
                    });
                    self.terminal_hosts.insert(id, host);
                }
                self.terminals = Some(commands);
                if self.client.is_some() || self.connect().await.is_ok() {
                    self.subscribe_missing().await;
                }
            }
            PluginTimelineCommand::ForgetTerminals => {
                self.terminals = None;
                self.terminal_hosts.clear();
                if let (Some(Some(id)), Some(client)) =
                    (self.terminals_subscription.take(), &mut self.client)
                    && let Err(error) = client.release_subscription(&id).await
                    && !matches!(error, ClientError::Rpc { .. })
                {
                    self.disconnect();
                }
            }
            PluginTimelineCommand::File(command) => {
                let files = self
                    .files
                    .get_or_insert_with(|| plugin_files::spawn(self.connector.clone()));
                let _ = files.send(command);
            }
            PluginTimelineCommand::Session(command) => {
                let session = self
                    .session
                    .get_or_insert_with(|| plugin_session::spawn(self.connector.clone()));
                let _ = session.send(command);
            }
            PluginTimelineCommand::Connect {
                operation_id,
                server_id,
                events,
            } => {
                let commands = spawn(ComposerConnector {
                    host: Some(server_id),
                    ..self.connector.clone()
                });
                let connect = PluginSessionCommand::Connect {
                    events: events.clone(),
                };
                let _ = commands.send(PluginTimelineCommand::Session(connect));
                self.hosts.insert(operation_id, Host { commands, events });
            }
            PluginTimelineCommand::Host(connection, command) => {
                if let Some(host) = self.hosts.get(&connection) {
                    let _ = host.commands.send(*command);
                } else {
                    command.refuse("The host connection was released");
                }
            }
            PluginTimelineCommand::Cancel { operation_id } => {
                if let Some(host) = self.hosts.remove(&operation_id) {
                    host.events.send(RpcSubscriptionEvent::Closed(None));
                    return;
                }
                for host in self.hosts.values() {
                    let _ = host
                        .commands
                        .send(PluginTimelineCommand::Cancel { operation_id });
                }
                if let Some(session) = &self.session {
                    let _ = session.send(PluginSessionCommand::Cancel { operation_id });
                }
                if let Some(files) = &self.files {
                    let _ = files.send(PluginFileCommand::Cancel { operation_id });
                }
                let Some(stream) = self.streams.remove(&operation_id) else {
                    return;
                };
                self.unsubscribe_unwatched(&stream.agent_id).await;
                stream.events.send(RpcSubscriptionEvent::Closed(None));
            }
            PluginTimelineCommand::Fetch {
                agent_id,
                options,
                completion,
            } => {
                let result = self.fetch(&agent_id, options).await;
                completion.complete(
                    result
                        .map(|page| RpcOutput::Json(Some(page)))
                        .map_err(HostCallError::new),
                );
            }
        }
    }

    async fn connect(&mut self) -> Result<(), String> {
        let client = self
            .connector
            .connect_displayed()
            .await
            .map_err(|error| client_error_parts(Lang::En, error).1)?;
        self.subscribed.clear();
        self.terminals_subscription = None;
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) {
        self.client = None;
        self.subscribed.clear();
        self.terminals_subscription = None;
        self.restoring = true;
    }

    /// Subscribes the watched agents this connection does not stream yet, then reports each of
    /// their streams as ready, or as restored after a lost connection.
    async fn subscribe_missing(&mut self) {
        if self.observe_terminals().await.is_err() {
            return self.disconnect();
        }
        let mut missing: Vec<String> = self
            .streams
            .values()
            .map(|stream| stream.agent_id.clone())
            .filter(|agent_id| !self.subscribed.contains_key(agent_id))
            .collect();
        missing.sort();
        missing.dedup();
        for agent_id in missing {
            match self.observe(&agent_id).await {
                Ok(subscription) => {
                    self.subscribed.insert(agent_id, subscription);
                }
                Err(ClientError::Rpc { message, .. }) => {
                    self.streams.retain(|_, stream| {
                        let keep = stream.agent_id != agent_id;
                        if !keep {
                            stream
                                .events
                                .send(RpcSubscriptionEvent::Closed(Some(message.clone())));
                        }
                        keep
                    });
                }
                Err(_) => return self.disconnect(),
            }
        }
        for stream in self.streams.values_mut() {
            let Some(subscription) = self.subscribed.get(&stream.agent_id) else {
                continue;
            };
            let started = std::mem::replace(&mut stream.ready, true);
            if started && !self.restoring {
                continue;
            }
            // The SDK keeps the first one to itself.
            let kind = if started {
                "subscription_restored"
            } else {
                "$subscribed"
            };
            stream.send(json!({
                "agentId": stream.agent_id,
                "subscriptionId": subscription,
                "event": { "type": kind },
            }));
            if !started {
                stream.events.send(RpcSubscriptionEvent::Ready);
            }
        }
        self.restoring = false;
    }

    /// An owned connection holds one subscription per agent. A legacy host keeps a single set of
    /// agents, so it is sent whole; one without selective timelines streams every agent already.
    async fn observe(&mut self, agent_id: &str) -> Result<Option<String>, ClientError> {
        let Some(client) = &mut self.client else {
            return Ok(None);
        };
        let mut agents = vec![agent_id.to_owned()];
        if !client.owned_subscriptions() {
            agents.extend(self.subscribed.keys().cloned());
        }
        Ok(client
            .observe_timeline(agents)
            .await?
            .and_then(|observed| observed.subscription_id))
    }

    /// Only a broken connection is an error; a host that cannot list its terminals is reported.
    async fn observe_terminals(&mut self) -> Result<(), ClientError> {
        let (Some(client), Some(commands), None) = (
            &mut self.client,
            &self.terminals,
            &self.terminals_subscription,
        ) else {
            return Ok(());
        };
        let host = client.server_info().server_id.as_str().to_owned();
        let (subscription, terminals) = match client.observe_terminals(None, None).await {
            Ok(observed) => {
                let terminals = terminal_entities(&host, observed.snapshot.terminals);
                (observed.subscription_id, Ok(terminals))
            }
            Err(ClientError::Rpc { message, .. }) => (None, Err(message)),
            Err(error) => return Err(error),
        };
        let _ = commands.send(PluginPanelCommand::TerminalsChanged(host, terminals));
        self.terminals_subscription = Some(subscription);
        Ok(())
    }

    async fn unsubscribe_unwatched(&mut self, agent_id: &str) {
        if self
            .streams
            .values()
            .any(|stream| stream.agent_id == agent_id)
        {
            return;
        }
        let Some(subscription) = self.subscribed.remove(agent_id) else {
            return;
        };
        let Some(client) = &mut self.client else {
            return;
        };
        let result = match subscription {
            Some(id) => client.release_subscription(&id).await,
            None => {
                let agents = self.subscribed.keys().cloned().collect();
                client.observe_timeline(agents).await.map(|_| ())
            }
        };
        if result.is_err_and(|error| !matches!(error, ClientError::Rpc { .. })) {
            self.disconnect();
        }
    }

    async fn fetch(&mut self, agent_id: &str, options: Value) -> Result<Value, String> {
        if self.client.is_none() {
            self.connect().await?;
            self.subscribe_missing().await;
        }
        let client = self
            .client
            .as_mut()
            .ok_or("The daemon connection was lost")?;
        let request_id = new_request_id();
        let request = timeline_request(
            &request_id,
            agent_id,
            options,
            client.supports_whole_turn_timeline(),
        )?;
        let message = SessionInboundMessage::FetchAgentTimeline(Box::new(request));
        match client.request(message, &request_id).await {
            Ok(SessionOutboundMessage::FetchAgentTimelineResponse { payload }) => {
                let page = serde_json::to_value(payload).map_err(|error| error.to_string())?;
                match page["error"].as_str() {
                    Some(error) => Err(error.to_owned()),
                    None => Ok(page),
                }
            }
            Ok(_) => Err("expected fetch_agent_timeline_response".into()),
            Err(error) => {
                if client.is_closed() {
                    self.disconnect();
                }
                Err(client_error_parts(Lang::En, error).1)
            }
        }
    }

    fn deliver(&self, message: SessionOutboundMessage) {
        if let SessionOutboundMessage::TerminalsChanged { payload } = message {
            if let (Some(client), Some(commands), Some(current)) =
                (&self.client, &self.terminals, &self.terminals_subscription)
                && payload.subscription_id == *current
            {
                let host = client.server_info().server_id.as_str().to_owned();
                let terminals = Ok(terminal_entities(&host, payload.terminals));
                let _ = commands.send(PluginPanelCommand::TerminalsChanged(host, terminals));
            }
            return;
        }
        let Some((agent_id, subscription, payload)) = timeline_update(message) else {
            return;
        };
        // A replaced subscription can still have frames in flight.
        if let (Some(tag), Some(Some(current))) = (&subscription, self.subscribed.get(&agent_id))
            && tag != current
        {
            return;
        }
        for stream in self.streams.values() {
            if stream.agent_id == agent_id {
                stream.send(payload.clone());
            }
        }
    }
}

/// Upstream `PluginTerminalSnapshot`s, without the terminals no workspace owns.
fn terminal_entities(host: &str, terminals: Vec<paseo_protocol::TerminalListItem>) -> Vec<String> {
    terminals
        .into_iter()
        .filter_map(|terminal| {
            let workspace = terminal.workspace_id.filter(|id| !id.is_empty())?;
            let entity = json!({
                "ref": ["terminal", host, terminal.id],
                "hostId": host,
                "workspace": ["workspace", host, workspace],
                "title": terminal.title.unwrap_or(terminal.name),
                "createdAt": terminal.created_at.as_value(),
                "isScript": terminal.is_script == Some(true),
            });
            Some(entity.to_string())
        })
        .collect()
}

pub(super) async fn next_message(
    client: &mut Option<DaemonClient>,
) -> Result<SessionOutboundMessage, ClientError> {
    match client {
        Some(client) => client.next_session_message().await,
        None => std::future::pending().await,
    }
}

fn timeline_request(
    request_id: &str,
    agent_id: &str,
    options: Value,
    whole_turns: bool,
) -> Result<FetchAgentTimelineRequestPayload, String> {
    let mut request = match options {
        Value::Object(options) => options,
        Value::Null => serde_json::Map::new(),
        _ => return Err("timeline.refetch takes an options object".into()),
    };
    request.insert("requestId".into(), request_id.into());
    request.insert("agentId".into(), agent_id.into());
    if !whole_turns {
        request.remove("wholeTurns");
    }
    serde_json::from_value(Value::Object(request)).map_err(|error| error.to_string())
}

/// The agent, the subscription tag and the SDK's `PaseoAgentTimelineEvent` of a live message.
fn timeline_update(message: SessionOutboundMessage) -> Option<(String, Option<String>, Value)> {
    match message {
        SessionOutboundMessage::AgentStream { payload } => {
            let value = serde_json::to_value(&payload).ok()?;
            Some((payload.agent_id, payload.subscription_id, value))
        }
        SessionOutboundMessage::AgentTimelineReplacement { payload } => {
            let event = json!({ "type": "replacement", "epoch": payload.epoch });
            let value = json!({ "agentId": payload.agent_id, "event": event });
            Some((payload.agent_id, payload.subscription_id, value))
        }
        SessionOutboundMessage::AgentTimelineRewind { payload } => {
            let event = json!({
                "type": "rewind",
                "epoch": payload.epoch,
                "seq": payload.seq,
                "retireFromSeq": payload.retire_from_seq,
            });
            let value = json!({ "agentId": payload.agent_id, "event": event });
            Some((payload.agent_id, payload.subscription_id, value))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refetch_options_become_a_request_the_host_supports() {
        let options = json!({ "direction": "tail", "limit": 100, "projection": "projected", "wholeTurns": true });
        let request = timeline_request("r1", "agent-1", options.clone(), false).unwrap();
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({ "requestId": "r1", "agentId": "agent-1", "direction": "tail", "limit": 100, "projection": "projected" })
        );
        let request = timeline_request("r1", "agent-1", options, true).unwrap();
        assert_eq!(request.whole_turns, Some(true));
        assert!(timeline_request("r1", "agent-1", Value::Null, true).is_ok());
        assert!(timeline_request("r1", "agent-1", json!("tail"), true).is_err());
    }

    #[test]
    fn owned_terminals_become_entities() {
        let item = |value| serde_json::from_value(value).unwrap();
        let entities = terminal_entities(
            "host",
            vec![
                item(
                    json!({"id": "t1", "name": "zsh", "title": "build", "workspaceId": "w1",
                    "createdAt": "2026-12-24T00:00:00.000Z"}),
                ),
                item(json!({"id": "t2", "name": "legacy"})),
            ],
        );
        let entities: Vec<Value> = entities
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        assert_eq!(
            entities,
            [json!({"ref": ["terminal", "host", "t1"], "hostId": "host",
                "workspace": ["workspace", "host", "w1"], "title": "build",
                "createdAt": "2026-12-24T00:00:00.000Z", "isScript": false})]
        );
    }

    #[test]
    fn live_messages_become_sdk_timeline_events() {
        let message = |value: Value| serde_json::from_value(value).unwrap();
        let (agent, tag, event) = timeline_update(message(json!({
            "type": "agent.timeline.replacement",
            "payload": { "agentId": "a", "epoch": "e2", "subscriptionId": "s1" }
        })))
        .unwrap();
        assert_eq!((agent.as_str(), tag.as_deref()), ("a", Some("s1")));
        assert_eq!(
            event,
            json!({ "agentId": "a", "event": { "type": "replacement", "epoch": "e2" } })
        );
        let (_, _, event) = timeline_update(message(json!({
            "type": "agent_stream",
            "payload": { "agentId": "a", "timestamp": "2026-12-22T00:00:00.000Z", "seq": 3, "epoch": "e2",
                "event": { "type": "timeline", "provider": "claude",
                    "item": { "type": "assistant_message", "text": "hi" } } }
        })))
        .unwrap();
        assert_eq!(event["event"]["item"]["text"], "hi");
        assert_eq!(event["timestamp"], "2026-12-22T00:00:00.000Z");
    }
}
