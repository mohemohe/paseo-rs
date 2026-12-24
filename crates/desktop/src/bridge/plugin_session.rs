//! The session messages of client plugins (`client.paseo`).
//!
//! All plugins share one connection to the displayed host, opened on first use. Requests are
//! answered in any order, as waiting for an agent can take minutes. A subscription survives a
//! lost connection: it is sent again and its plugin hears the current snapshot.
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

    /// The key of a creation that reports its steps. Those carry it instead of a subscription,
    /// and it must not be sent twice.
    fn creation(&self) -> Option<&str> {
        let message = &self.request.message;
        (message["subscribe"] == true)
            .then(|| message["idempotencyKey"].as_str())
            .flatten()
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
                    Err(ClientError::Rpc { request_id, request_type, code, message }) => {
                        let error = json!({
                            "message": message,
                            "requestId": request_id,
                            "requestType": request_type,
                            "code": code,
                        });
                        self.fail(&request_id, error);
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
        if let Some(client) = self.client.take() {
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
                    return complete(&completion, json!({ "error": { "message": error } }));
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
                complete(
                    &completion,
                    match sent {
                        Ok(()) => json!({}),
                        Err(error) => json!({ "error": { "message": error } }),
                    },
                );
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
                                stream.fail(json!({ "message": error }));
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

    async fn connected(&mut self) -> Result<(), String> {
        if self.client.is_none() {
            self.connect().await?;
            self.restore().await;
        }
        Ok(())
    }

    async fn connect(&mut self) -> Result<(), String> {
        let client = self
            .connector
            .connect_displayed()
            .await
            .map_err(|error| client_error_parts(Lang::En, error).1)?;
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) {
        self.client = None;
        let lost = json!({ "message": CONNECTION_LOST });
        for (_, pending) in std::mem::take(&mut self.pending) {
            match pending.reply {
                Reply::Request(_, completion) => {
                    complete(&completion, json!({ "error": lost.clone() }));
                }
                Reply::Released(events) => released(events),
                Reply::Stream(_) => {}
            }
        }
        for (id, mut stream) in std::mem::take(&mut self.streams) {
            if stream.creation().is_some() {
                stream.fail(lost.clone());
            } else {
                stream.subscription = None;
                self.streams.insert(id, stream);
            }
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
        let request = stream.request.clone();
        self.send(request, Reply::Stream(operation_id)).await;
    }

    async fn release(&mut self, subscription: &str, reply: Reply) {
        let request = PluginSessionRequest {
            message: json!({
                "type": "subscription.release.request",
                "subscriptionId": subscription,
            }),
            timeout: None,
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
            self.fail(&request_id, json!({ "message": error }));
        }
    }

    async fn write(&mut self, message: Value) -> Result<(), String> {
        let message: SessionInboundMessage =
            serde_json::from_value(message).map_err(|error| error.to_string())?;
        let client = self.client.as_mut().ok_or(CONNECTION_LOST)?;
        match client.send(message).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if client.is_closed() {
                    self.disconnect();
                }
                Err(client_error_parts(Lang::En, error).1)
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
                        stream.subscription = subscription;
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
            stream.send(update);
        }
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
