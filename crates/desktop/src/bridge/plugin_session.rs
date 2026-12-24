//! The session messages of client plugins (`client.paseo`).
//!
//! All plugins share one connection to the displayed host, opened on first use. Requests are
//! answered in any order, as waiting for an agent can take minutes. A subscription survives a
//! lost connection: it is sent again and its plugin hears the current snapshot. A creation goes on
//! without us, so a new connection asks how far it got.
use super::plugin_timelines::{RECONNECT_DELAY, next_message};
use super::*;
use paseo_client::ClientError;
use paseo_plugin_ui::{HostCompletion, PluginSessionRequest, RpcEventSink};
use paseo_protocol::ProviderSnapshotEntry;
use serde_json::json;

type Completion = HostCompletion<Result<RpcOutput, HostCallError>>;

const CONNECTION_LOST: &str = "The daemon connection was lost";

pub(crate) enum PluginSessionCommand {
    Request {
        operation_id: u64,
        request: PluginSessionRequest,
        completion: Completion,
    },
    /// A message without an answer.
    Send {
        message: Value,
        completion: Completion,
    },
    Subscribe {
        operation_id: u64,
        request: PluginSessionRequest,
        events: RpcEventSink,
    },
    Cancel {
        operation_id: u64,
    },
    /// Connects now rather than on first use, and reports it once.
    Connect {
        events: RpcEventSink,
    },
    /// The id and features of the host, and whether it runs on this computer.
    Info {
        completion: Completion,
    },
}

enum Reply {
    Request(u64, Completion),
    Stream(u64),
    /// The release of a cancelled stream's subscription, with who waits for it.
    Released(Option<RpcEventSink>),
}

struct Pending {
    reply: Reply,
    kind: String,
    limit: Option<Duration>,
    deadline: Option<time::Instant>,
}

struct Stream {
    request: PluginSessionRequest,
    events: RpcEventSink,
    /// This connection's subscription.
    subscription: Option<String>,
    /// A creation whose answer was lost with its connection; its steps bring the result.
    recovering: bool,
}

impl Stream {
    fn send(&self, event: Value) {
        self.events
            .send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(event))));
    }

    fn fail(self, error: Value) {
        self.send(json!({ "error": error }));
        self.events.send(RpcSubscriptionEvent::Closed(None));
    }

    /// The key of a creation that reports its steps. Those carry it instead of a subscription.
    fn creation(&self) -> Option<&str> {
        let message = &self.request.message;
        (message["subscribe"] == true)
            .then(|| message["idempotencyKey"].as_str())
            .flatten()
    }

    /// Asks for the steps of a creation that was sent over an earlier connection.
    fn recovery(&self) -> Option<PluginSessionRequest> {
        let key = self.creation().filter(|_| self.recovering)?;
        let kind = self.request.kind().split('.').next();
        Some(PluginSessionRequest {
            message: json!({
                "type": "creation.subscribe.request",
                "kind": kind,
                "idempotencyKey": key,
            }),
            ..self.request.clone()
        })
    }

    /// Reports one step of a creation, and its result if that was lost.
    fn step(&self, update: Value) {
        let creation = &update["update"]["payload"];
        let settled = matches!(creation["phase"].as_str(), Some("completed" | "failed"));
        let result = (self.recovering && settled).then(|| {
            json!({ "snapshot": {
                "agent": creation["agent"],
                "workspace": creation["workspace"],
                "setupSkippedReason": creation["setupSkippedReason"],
                "error": creation["error"],
                "errorCode": creation["errorCode"],
                "creation": creation,
            } })
        });
        self.send(update);
        if let Some(result) = result {
            self.send(result);
        }
    }
}

struct Session {
    connector: ComposerConnector,
    client: Option<DaemonClient>,
    pending: BTreeMap<String, Pending>,
    streams: BTreeMap<u64, Stream>,
}

pub(super) fn spawn(
    connector: ComposerConnector,
) -> tokio_mpsc::UnboundedSender<PluginSessionCommand> {
    let (sender, commands) = tokio_mpsc::unbounded_channel();
    let session = Session {
        connector,
        client: None,
        pending: BTreeMap::new(),
        streams: BTreeMap::new(),
    };
    tokio::spawn(session.run(commands));
    sender
}

impl Session {
    async fn run(mut self, mut commands: tokio_mpsc::UnboundedReceiver<PluginSessionCommand>) {
        loop {
            let waiting = self.client.is_none() && !self.streams.is_empty();
            let deadline = self.pending.values().filter_map(|p| p.deadline).min();
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(command) => self.handle(command).await,
                    None => break,
                },
                () = async {
                    match deadline {
                        Some(deadline) => time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => self.expire(),
                message = next_message(&mut self.client) => match message {
                    Ok(message) => self.deliver(message).await,
                    Err(error @ ClientError::Rpc { .. }) => {
                        let error = error_value(error);
                        let request_id = error["requestId"].as_str().unwrap_or_default();
                        self.fail(request_id, error.clone());
                    }
                    Err(ClientError::InvalidResponse { request_id, message, .. }) => {
                        self.fail(&request_id, json!({ "message": message }));
                    }
                    Err(_) => self.disconnect(),
                },
                _ = time::sleep(RECONNECT_DELAY), if waiting => {
                    if self.connect().await.is_ok() {
                        self.restore().await;
                    }
                }
            }
        }
        let client = self.client.take();
        self.disconnect();
        for (_, stream) in std::mem::take(&mut self.streams) {
            stream.fail(json!({ "message": "Daemon client closed" }));
        }
        if let Some(client) = client {
            client.close().await;
        }
    }

    async fn handle(&mut self, command: PluginSessionCommand) {
        match command {
            PluginSessionCommand::Request {
                operation_id,
                request,
                completion,
            } => {
                if let Err(error) = self.connected().await {
                    return complete(&completion, json!({ "error": error }));
                }
                let reply = Reply::Request(operation_id, completion);
                self.send(request, reply).await;
            }
            PluginSessionCommand::Send {
                message,
                completion,
            } => {
                let sent = match self.connected().await {
                    Ok(()) => self.write(message).await,
                    Err(error) => Err(error),
                };
                complete(&completion, outcome(sent));
            }
            PluginSessionCommand::Connect { events } => {
                let connected = outcome(self.connected().await);
                if connected.get("error").is_none() {
                    events.send(RpcSubscriptionEvent::Ready);
                }
                events.send(RpcSubscriptionEvent::Event(RpcOutput::Json(Some(
                    connected,
                ))));
            }
            PluginSessionCommand::Info { completion } => {
                let connected = self.connected().await;
                let info = match (connected, &self.client) {
                    (Ok(()), Some(client)) => {
                        let host = client.server_info();
                        json!({ "info": {
                            "serverId": host.server_id.as_str(),
                            "features": host.features,
                            "local": self.connector.local(),
                        } })
                    }
                    (Ok(()), None) => json!({ "error": lost() }),
                    (Err(error), _) => json!({ "error": error }),
                };
                complete(&completion, info);
            }
            PluginSessionCommand::Subscribe {
                operation_id,
                mut request,
                events,
            } => {
                identify(&mut request.message);
                let stream = Stream {
                    request,
                    events,
                    subscription: None,
                    recovering: false,
                };
                let creation = stream.creation().is_some();
                self.streams.insert(operation_id, stream);
                if self.client.is_some() {
                    self.subscribe(operation_id).await;
                } else {
                    match self.connect().await {
                        Ok(()) => self.restore().await,
                        // The plugin waits for a result, and may not want it any more later.
                        Err(error) if creation => {
                            if let Some(stream) = self.streams.remove(&operation_id) {
                                stream.fail(error);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            PluginSessionCommand::Cancel { operation_id } => {
                self.pending
                    .retain(|_, pending| !matches!(pending.reply, Reply::Request(id, _) if id == operation_id));
                let Some(stream) = self.streams.remove(&operation_id) else {
                    return;
                };
                match stream.subscription {
                    Some(id) if self.client.is_some() => {
                        self.release(&id, Reply::Released(Some(stream.events)))
                            .await;
                    }
                    // A subscription still on its way is released when its answer arrives.
                    _ => stream.events.send(RpcSubscriptionEvent::Closed(None)),
                }
            }
        }
    }

    async fn connected(&mut self) -> Result<(), Value> {
        if self.client.is_none() {
            self.connect().await?;
            self.restore().await;
        }
        Ok(())
    }

    async fn connect(&mut self) -> Result<(), Value> {
        let client = self
            .connector
            .connect_displayed()
            .await
            .map_err(error_value)?;
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) {
        self.client = None;
        for (_, pending) in std::mem::take(&mut self.pending) {
            match pending.reply {
                Reply::Request(_, completion) => {
                    complete(&completion, json!({ "error": lost() }));
                }
                Reply::Released(events) => released(events),
                Reply::Stream(_) => {}
            }
        }
        for stream in self.streams.values_mut() {
            stream.subscription = None;
            stream.recovering = stream.creation().is_some();
        }
    }

    async fn restore(&mut self) {
        for id in self.streams.keys().copied().collect::<Vec<_>>() {
            self.subscribe(id).await;
        }
    }

    async fn subscribe(&mut self, operation_id: u64) {
        let Some(stream) = self.streams.get(&operation_id) else {
            return;
        };
        let request = stream.recovery().unwrap_or_else(|| stream.request.clone());
        self.send(request, Reply::Stream(operation_id)).await;
    }

    async fn release(&mut self, subscription: &str, reply: Reply) {
        let request = PluginSessionRequest {
            message: json!({
                "type": "subscription.release.request",
                "subscriptionId": subscription,
            }),
            timeout: None,
            connection: None,
        };
        self.send(request, reply).await;
    }

    async fn send(&mut self, request: PluginSessionRequest, reply: Reply) {
        let kind = request.kind().to_owned();
        let mut message = request.message;
        identify(&mut message);
        let request_id = message["requestId"].as_str().unwrap_or_default().to_owned();
        let pending = Pending {
            reply,
            kind,
            limit: request.timeout,
            deadline: request.timeout.map(|limit| time::Instant::now() + limit),
        };
        self.pending.insert(request_id.clone(), pending);
        if let Err(error) = self.write(message).await {
            self.fail(&request_id, error);
        }
    }

    async fn write(&mut self, message: Value) -> Result<(), Value> {
        let message: SessionInboundMessage = serde_json::from_value(message)
            .map_err(|error| json!({ "message": error.to_string() }))?;
        let client = self.client.as_mut().ok_or_else(lost)?;
        match client.send(message).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if client.is_closed() {
                    self.disconnect();
                }
                Err(error_value(error))
            }
        }
    }

    fn expire(&mut self) {
        let now = time::Instant::now();
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline.is_some_and(|deadline| deadline <= now))
            .map(|(id, pending)| {
                let limit = pending.limit.unwrap_or_default().as_millis();
                (
                    id.clone(),
                    format!("No response to {} after {limit}ms", pending.kind),
                )
            })
            .collect();
        for (id, message) in expired {
            self.fail(&id, json!({ "message": message }));
        }
    }

    fn fail(&mut self, request_id: &str, error: Value) {
        let Some(pending) = self.pending.remove(request_id) else {
            return;
        };
        match pending.reply {
            Reply::Request(_, completion) => complete(&completion, json!({ "error": error })),
            Reply::Stream(id) => {
                if let Some(stream) = self.streams.remove(&id) {
                    stream.fail(error);
                }
            }
            Reply::Released(events) => released(events),
        }
    }

    async fn deliver(&mut self, message: SessionOutboundMessage) {
        let Some((kind, payload)) = message_parts(message) else {
            return;
        };
        let request_id = payload["requestId"].as_str().unwrap_or_default();
        if let Some(pending) = self.pending.remove(request_id) {
            match pending.reply {
                Reply::Request(_, completion) => {
                    complete(&completion, json!({ "payload": payload }));
                }
                Reply::Released(events) => released(events),
                Reply::Stream(id) => {
                    let subscription = payload["subscriptionId"].as_str().map(str::to_owned);
                    if let Some(stream) = self.streams.get_mut(&id) {
                        // The answer of a creation has none, but its recovery had.
                        stream.subscription = subscription.or(stream.subscription.take());
                        if stream.recovering {
                            self.recovered(id, payload).await;
                            return;
                        }
                        stream.events.send(RpcSubscriptionEvent::Ready);
                        stream.send(json!({ "snapshot": payload }));
                    } else if let Some(subscription) = subscription {
                        self.release(&subscription, Reply::Released(None)).await;
                    }
                }
            }
            return;
        }
        let update = json!({ "update": { "type": kind, "payload": payload } });
        let payload = &update["update"]["payload"];
        let stream = if let Some(id) = payload["subscriptionId"].as_str() {
            self.streams
                .values()
                .find(|stream| stream.subscription.as_deref() == Some(id))
        } else if let Some(key) = payload["idempotencyKey"].as_str() {
            self.streams
                .values()
                .find(|stream| stream.creation() == Some(key))
        } else {
            None
        };
        if let Some(stream) = stream {
            stream.step(update);
        }
    }

    /// The daemon told how far a creation got, or that it never heard of it.
    async fn recovered(&mut self, id: u64, mut payload: Value) {
        if payload["error"].is_string() {
            if let Some(stream) = self.streams.remove(&id) {
                stream.fail(json!({ "message": payload["error"] }));
            }
            return;
        }
        let Some(stream) = self.streams.get_mut(&id) else {
            return;
        };
        match payload["snapshot"].take() {
            Value::Null => {
                stream.recovering = false;
                self.subscribe(id).await;
            }
            creation => stream.step(json!({ "update": { "payload": creation } })),
        }
    }
}

fn lost() -> Value {
    json!({ "message": CONNECTION_LOST, "code": "DAEMON_CONNECTION_LOST" })
}

fn outcome(result: Result<(), Value>) -> Value {
    match result {
        Ok(()) => json!({}),
        Err(error) => json!({ "error": error }),
    }
}

fn error_value(error: ClientError) -> Value {
    match error {
        ClientError::Rpc {
            request_id,
            request_type,
            code,
            message,
        } => json!({
            "message": message,
            "requestId": request_id,
            "requestType": request_type,
            "code": code,
        }),
        error => json!({ "message": client_error_parts(Lang::En, error).1 }),
    }
}

fn released(events: Option<RpcEventSink>) {
    if let Some(events) = events {
        events.send(RpcSubscriptionEvent::Closed(None));
    }
}

fn complete(completion: &Completion, value: Value) {
    completion
        .clone()
        .complete(Ok(RpcOutput::Json(Some(value))));
}

/// The ids the SDK gives its messages.
fn identify(message: &mut Value) {
    let field = match message["type"].as_str() {
        Some("agent.create.request" | "workspace.create.request") => Some("idempotencyKey"),
        Some("send_agent_message_request") => Some("messageId"),
        _ => None,
    };
    let Some(message) = message.as_object_mut() else {
        return;
    };
    for field in field.into_iter().chain(["requestId"]) {
        if message.get(field).is_none_or(Value::is_null) {
            message.insert(field.to_owned(), new_request_id().into());
        }
    }
}

/// The type and payload of a message, with the providers of a compact snapshot spelled out.
fn message_parts(message: SessionOutboundMessage) -> Option<(String, Value)> {
    let providers = match &message {
        SessionOutboundMessage::GetProvidersSnapshotResponse { payload } => {
            Some((payload.resolved_entries().ok()?, payload.fetched_at.clone()))
        }
        SessionOutboundMessage::ProvidersSnapshotUpdate { payload } => {
            let entries = match &payload.compact_snapshot {
                Some(compact) => compact.expand().ok()?,
                None => payload.entries.clone(),
            };
            Some((entries, payload.fetched_at.clone()))
        }
        _ => None,
    };
    let Value::Object(mut message) = serde_json::to_value(message).ok()? else {
        return None;
    };
    let Value::String(kind) = message.remove("type")? else {
        return None;
    };
    let mut payload = message.remove("payload").unwrap_or_default();
    if let Some((mut entries, fetched_at)) = providers {
        for ProviderSnapshotEntry {
            provider,
            fetched_at: freshness,
            ..
        } in &mut entries
        {
            if let Some(at) = fetched_at.as_ref().and_then(|times| times.get(provider)) {
                *freshness = Some(at.clone());
            }
        }
        payload["entries"] = serde_json::to_value(entries).ok()?;
    }
    Some((kind, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_get_the_ids_the_sdk_gives_them() {
        let mut create = json!({ "type": "agent.create.request", "requestId": null });
        identify(&mut create);
        assert!(create["idempotencyKey"].is_string() && create["requestId"].is_string());
        let mut send = json!({
            "type": "send_agent_message_request", "messageId": "m1", "requestId": "r1",
        });
        identify(&mut send);
        assert_eq!(
            (&send["messageId"], &send["requestId"]),
            (&json!("m1"), &json!("r1"))
        );
        let mut read = json!({ "type": "fetch_agent_request" });
        identify(&mut read);
        assert!(read["requestId"].is_string());
        assert_eq!(read.as_object().unwrap().len(), 2);
    }

    #[test]
    fn compact_provider_snapshots_are_spelled_out() {
        let entry: ProviderSnapshotEntry = serde_json::from_value(json!({
            "provider": "claude", "status": "ready", "enabled": true,
            "models": [{ "provider": "claude", "id": "opus", "label": "Opus" }],
        }))
        .unwrap();
        let compact = paseo_protocol::CompactProviderSnapshot::compact(&[entry]);
        let message = serde_json::from_value(json!({
            "type": "get_providers_snapshot_response",
            "payload": {
                "entries": [], "compactSnapshot": compact, "snapshotHash": "h1",
                "fetchedAt": { "claude": "2026-12-25T00:00:00.000Z" },
                "generatedAt": "2026-12-25T00:00:00.000Z", "requestId": "r1",
            },
        }))
        .unwrap();
        let (kind, payload) = message_parts(message).unwrap();
        assert_eq!(kind, "get_providers_snapshot_response");
        assert_eq!(payload["entries"][0]["models"][0]["id"], "opus");
        assert_eq!(
            payload["entries"][0]["fetchedAt"],
            "2026-12-25T00:00:00.000Z"
        );
    }
}
