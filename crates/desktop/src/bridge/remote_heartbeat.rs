//! Dedicated heartbeat connections to peer hosts while a remote agent is on screen.
//!
//! The daemon records a source's heartbeat on the connection that sent it. A peer view
//! therefore keeps one routed connection open per host instead of reconnecting for each
//! heartbeat (upstream opens one client per server). Notification suppression only counts
//! sources that subscribed to attention delivery and opted into notifications, so the
//! connection registers the same event subscription before its first heartbeat and forwards
//! the attention events it receives.
use super::*;
use paseo_protocol::{ClientHeartbeatPayload, SessionEventSubscription, SessionOutboundMessage};
use std::future::Future;
use std::sync::Arc;

/// Attention events the dedicated connection subscribes to with notifications enabled.
const REMOTE_ATTENTION_EVENTS: [SessionEventSubscription; 2] = [
    SessionEventSubscription::AgentAttentionRequired,
    SessionEventSubscription::TerminalAttentionRequired,
];

/// One update for a peer host's dedicated heartbeat connection.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum RemoteHeartbeat {
    Send(ClientHeartbeatPayload),
    /// Send a last heartbeat without a focused agent, then close the connection.
    Finish(ClientHeartbeatPayload),
}

type Spawn = Box<dyn Fn(String, tokio_mpsc::UnboundedReceiver<RemoteHeartbeat>) + Send>;
type Emit = Arc<dyn Fn(BridgeEvent) + Send + Sync>;

struct Task {
    updates: tokio_mpsc::UnboundedSender<RemoteHeartbeat>,
    last: ClientHeartbeatPayload,
}

/// Keeps one persistent heartbeat connection for the peer that owns the displayed remote
/// agent.
pub(super) struct RemoteHeartbeats {
    tasks: HashMap<String, Task>,
    spawn: Spawn,
}

impl RemoteHeartbeats {
    pub(super) fn new(
        connector: ComposerConnector,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        let emit: Emit = Arc::new(move |event| {
            let _ = emit(&events, &waker, event);
        });
        Self::with_spawner(Box::new(move |server_id, updates| {
            let connector = connector.clone();
            let emit = emit.clone();
            tokio::spawn(run(connector, server_id, updates, emit));
        }))
    }

    fn with_spawner(spawn: Spawn) -> Self {
        Self {
            tasks: HashMap::new(),
            spawn,
        }
    }

    pub(super) fn update(&mut self, server_id: String, payload: Option<ClientHeartbeatPayload>) {
        match payload {
            Some(payload) => self.send(server_id, payload),
            None => self.finish(&server_id),
        }
    }

    fn send(&mut self, server_id: String, payload: ClientHeartbeatPayload) {
        let others: Vec<String> = self
            .tasks
            .keys()
            .filter(|id| **id != server_id)
            .cloned()
            .collect();
        for other in others {
            self.finish(&other);
        }
        if let Some(task) = self.tasks.get_mut(&server_id)
            && task
                .updates
                .send(RemoteHeartbeat::Send(payload.clone()))
                .is_ok()
        {
            task.last = payload;
            return;
        }
        // A closed channel means the connection ended; open a new one on the next heartbeat.
        self.tasks.remove(&server_id);
        let (updates, receiver) = tokio_mpsc::unbounded_channel();
        if updates
            .send(RemoteHeartbeat::Send(payload.clone()))
            .is_err()
        {
            return;
        }
        (self.spawn)(server_id.clone(), receiver);
        self.tasks.insert(
            server_id,
            Task {
                updates,
                last: payload,
            },
        );
    }

    fn finish(&mut self, server_id: &str) {
        let Some(task) = self.tasks.remove(server_id) else {
            return;
        };
        let payload = ClientHeartbeatPayload {
            focused_agent_id: None.into(),
            ..task.last
        };
        let _ = task.updates.send(RemoteHeartbeat::Finish(payload));
    }
}

async fn run(
    connector: ComposerConnector,
    server_id: String,
    updates: tokio_mpsc::UnboundedReceiver<RemoteHeartbeat>,
    emit: Emit,
) {
    let Ok(client) = host_client(&connector, &server_id).await else {
        return;
    };
    if client.server_info().server_id.as_str() != server_id {
        client.close().await;
        return;
    }
    serve(client, server_id, updates, emit).await;
}

/// The peer session operations used by [`serve`], so the message order can be tested without
/// a manager and peer daemons.
trait HeartbeatPeer: Send {
    fn subscribe_attention(
        &mut self,
        events: &[SessionEventSubscription],
        notifications: Option<bool>,
    ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send;
    fn next_message(
        &mut self,
    ) -> impl Future<Output = Result<SessionOutboundMessage, paseo_client::ClientError>> + Send;
    fn send_heartbeat(
        &mut self,
        payload: ClientHeartbeatPayload,
    ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send;
    fn close(self) -> impl Future<Output = ()> + Send;
}

impl HeartbeatPeer for DaemonClient {
    fn subscribe_attention(
        &mut self,
        events: &[SessionEventSubscription],
        notifications: Option<bool>,
    ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send {
        async move { self.observe_events(events, notifications).await.map(|_| ()) }
    }

    fn next_message(
        &mut self,
    ) -> impl Future<Output = Result<SessionOutboundMessage, paseo_client::ClientError>> + Send
    {
        self.next_session_message()
    }

    fn send_heartbeat(
        &mut self,
        payload: ClientHeartbeatPayload,
    ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send {
        self.send_client_heartbeat(payload)
    }

    fn close(self) -> impl Future<Output = ()> + Send {
        DaemonClient::close(self)
    }
}

async fn serve<P: HeartbeatPeer>(
    mut peer: P,
    server_id: String,
    mut updates: tokio_mpsc::UnboundedReceiver<RemoteHeartbeat>,
    emit: Emit,
) {
    // The daemon only counts a source's heartbeat for notification suppression once the
    // source is subscribed to attention delivery and opted into notifications.
    if peer
        .subscribe_attention(&REMOTE_ATTENTION_EVENTS, Some(true))
        .await
        .is_err()
    {
        peer.close().await;
        return;
    }
    loop {
        tokio::select! {
            update = updates.recv() => {
                let Some(update) = update else {
                    break;
                };
                match update {
                    RemoteHeartbeat::Send(payload) => {
                        if peer.send_heartbeat(payload).await.is_err() {
                            break;
                        }
                    }
                    RemoteHeartbeat::Finish(payload) => {
                        let _ = peer.send_heartbeat(payload).await;
                        peer.close().await;
                        return;
                    }
                }
            }
            message = peer.next_message() => match message {
                Ok(message) => forward_peer_message(&server_id, message, &emit),
                // The routed connection closed, for example because the peer restarted.
                // Retire this task so the next heartbeat opens a new connection.
                Err(_) => break,
            },
        }
    }
    peer.close().await;
}

/// Forwards an attention event received on the dedicated peer connection through the same
/// desktop path as one received on the main events connection.
fn forward_peer_message(server_id: &str, message: SessionOutboundMessage, emit: &Emit) {
    match message {
        SessionOutboundMessage::AgentAttentionRequired { mut payload } => {
            if let Some(notification) = &mut payload.notification {
                notification.data.server_id = server_id.to_owned();
            }
            emit(BridgeEvent::AgentThoughtFinished {
                agent_id: payload.agent_id.clone(),
            });
            emit(BridgeEvent::Attention(payload));
        }
        SessionOutboundMessage::TerminalAttentionRequired { mut payload } => {
            payload.server_id = Some(server_id.to_owned());
            emit(BridgeEvent::TerminalAttention(payload));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(agent: Option<&str>) -> ClientHeartbeatPayload {
        ClientHeartbeatPayload {
            device_type: paseo_protocol::ClientDeviceType::Web,
            focused_agent_id: agent.map(str::to_owned).into(),
            focused_terminal_id: paseo_protocol::OptionalNullable::Null,
            last_activity_at: "2026-12-17T00:00:00.000Z".into(),
            app_visible: true,
            app_visibility_changed_at: None,
        }
    }

    #[tokio::test]
    async fn keeps_one_connection_per_peer_and_finishes_the_previous_one() {
        let (recorded, mut updates) = tokio_mpsc::unbounded_channel();
        let mut heartbeats =
            RemoteHeartbeats::with_spawner(Box::new(move |server_id, mut peer| {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    while let Some(update) = peer.recv().await {
                        recorded.send((server_id.clone(), update)).unwrap();
                    }
                });
            }));
        heartbeats.update("peer-a".into(), Some(payload(Some("agent-a"))));
        assert_eq!(
            updates.recv().await.unwrap(),
            (
                "peer-a".into(),
                RemoteHeartbeat::Send(payload(Some("agent-a")))
            )
        );
        // Repeated heartbeats reuse the same connection.
        heartbeats.update("peer-a".into(), Some(payload(Some("agent-b"))));
        assert_eq!(
            updates.recv().await.unwrap(),
            (
                "peer-a".into(),
                RemoteHeartbeat::Send(payload(Some("agent-b")))
            )
        );
        // Switching hosts finishes the previous peer's connection and opens the next one.
        heartbeats.update("peer-b".into(), Some(payload(Some("agent-c"))));
        let mut switched = vec![updates.recv().await.unwrap(), updates.recv().await.unwrap()];
        switched.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            switched,
            [
                ("peer-a".into(), RemoteHeartbeat::Finish(payload(None))),
                (
                    "peer-b".into(),
                    RemoteHeartbeat::Send(payload(Some("agent-c")))
                ),
            ]
        );
        // Leaving the remote view sends a final heartbeat without a focused agent and closes.
        heartbeats.update("peer-b".into(), None);
        assert_eq!(
            updates.recv().await.unwrap(),
            ("peer-b".into(), RemoteHeartbeat::Finish(payload(None)))
        );
        // A second stop for a peer without a connection is a no-op.
        heartbeats.update("peer-b".into(), None);
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn reconnects_after_the_peer_connection_closed() {
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = spawns.clone();
        let mut heartbeats = RemoteHeartbeats::with_spawner(Box::new(move |_server_id, peer| {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(peer);
            tokio::spawn(async {});
        }));
        heartbeats.update("peer".into(), Some(payload(Some("agent"))));
        heartbeats.update("peer".into(), Some(payload(Some("agent"))));
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
    }

    struct FakePeer {
        calls: tokio_mpsc::UnboundedSender<String>,
        incoming: tokio_mpsc::UnboundedReceiver<
            Result<SessionOutboundMessage, paseo_client::ClientError>,
        >,
    }

    impl HeartbeatPeer for FakePeer {
        fn subscribe_attention(
            &mut self,
            events: &[SessionEventSubscription],
            notifications: Option<bool>,
        ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send {
            let calls = self.calls.clone();
            let events = events
                .iter()
                .map(|event| format!("{event:?}"))
                .collect::<Vec<_>>()
                .join(",");
            async move {
                let _ = calls.send(format!("subscribe[{events}]={notifications:?}"));
                Ok(())
            }
        }

        fn next_message(
            &mut self,
        ) -> impl Future<Output = Result<SessionOutboundMessage, paseo_client::ClientError>> + Send
        {
            async move {
                match self.incoming.recv().await {
                    Some(message) => message,
                    None => Err(paseo_client::ClientError::Closed {
                        message: "peer closed".into(),
                    }),
                }
            }
        }

        fn send_heartbeat(
            &mut self,
            payload: ClientHeartbeatPayload,
        ) -> impl Future<Output = Result<(), paseo_client::ClientError>> + Send {
            let calls = self.calls.clone();
            async move {
                let _ = calls.send(format!("heartbeat:{:?}", payload.focused_agent_id.0));
                Ok(())
            }
        }

        fn close(self) -> impl Future<Output = ()> + Send {
            let calls = self.calls;
            async move {
                let _ = calls.send("close".into());
            }
        }
    }

    fn attention(agent_id: &str, server_id: &str) -> SessionOutboundMessage {
        SessionOutboundMessage::AgentAttentionRequired {
            payload: Box::new(paseo_protocol::AgentAttentionRequiredPayload {
                subscription_id: Some("subscription".into()),
                agent_id: agent_id.into(),
                reason: paseo_protocol::AttentionReason::Finished,
                timestamp: "2026-12-17T00:00:00.000Z".into(),
                should_notify: true,
                notification: Some(paseo_protocol::AttentionNotification {
                    title: "Agent finished".into(),
                    body: "Finished working.".into(),
                    data: paseo_protocol::AttentionNotificationData {
                        server_id: server_id.into(),
                        workspace_id: None,
                        agent_id: agent_id.into(),
                        reason: paseo_protocol::AttentionReason::Finished,
                    },
                }),
            }),
        }
    }

    fn fake_peer() -> (
        FakePeer,
        tokio_mpsc::UnboundedSender<Result<SessionOutboundMessage, paseo_client::ClientError>>,
        tokio_mpsc::UnboundedReceiver<String>,
    ) {
        let (calls, recorded) = tokio_mpsc::unbounded_channel();
        let (incoming, incoming_rx) = tokio_mpsc::unbounded_channel();
        (
            FakePeer {
                calls,
                incoming: incoming_rx,
            },
            incoming,
            recorded,
        )
    }

    fn collect_events() -> (Emit, tokio_mpsc::UnboundedReceiver<BridgeEvent>) {
        let (emitted, events) = tokio_mpsc::unbounded_channel();
        let emit: Emit = Arc::new(move |event| {
            emitted
                .send(event)
                .expect("test keeps the event receiver alive");
        });
        (emit, events)
    }

    #[tokio::test]
    async fn subscribes_before_the_first_heartbeat_and_forwards_attention() {
        let (peer, incoming, mut recorded) = fake_peer();
        let (updates, updates_rx) = tokio_mpsc::unbounded_channel();
        let (emit, mut events) = collect_events();
        updates
            .send(RemoteHeartbeat::Send(payload(Some("agent-a"))))
            .unwrap();
        let task = tokio::spawn(serve(peer, "peer".into(), updates_rx, emit));

        let subscribe = recorded.recv().await.unwrap();
        assert!(
            subscribe.contains("AgentAttentionRequired")
                && subscribe.contains("TerminalAttentionRequired")
                && subscribe.ends_with("=Some(true)"),
            "{subscribe}"
        );
        assert_eq!(
            recorded.recv().await.unwrap(),
            "heartbeat:Some(\"agent-a\")"
        );

        incoming
            .send(Ok(attention("agent-a", "stale-server")))
            .unwrap();
        assert!(matches!(
            events.recv().await.unwrap(),
            BridgeEvent::AgentThoughtFinished { agent_id } if agent_id == "agent-a"
        ));
        let BridgeEvent::Attention(attention_payload) = events.recv().await.unwrap() else {
            panic!("expected an attention event");
        };
        assert_eq!(attention_payload.agent_id, "agent-a");
        assert_eq!(
            attention_payload.subscription_id.as_deref(),
            Some("subscription")
        );
        assert_eq!(
            attention_payload
                .notification
                .expect("notification is forwarded")
                .data
                .server_id,
            "peer"
        );

        updates
            .send(RemoteHeartbeat::Finish(payload(None)))
            .unwrap();
        assert_eq!(recorded.recv().await.unwrap(), "heartbeat:None");
        assert_eq!(recorded.recv().await.unwrap(), "close");
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("serve finishes after the final heartbeat")
            .unwrap();
    }

    #[tokio::test]
    async fn retires_the_task_when_the_peer_route_closes() {
        let (peer, incoming, mut recorded) = fake_peer();
        let (updates, updates_rx) = tokio_mpsc::unbounded_channel();
        let (emit, _events) = collect_events();
        let task = tokio::spawn(serve(peer, "peer".into(), updates_rx, emit));
        assert!(recorded.recv().await.unwrap().starts_with("subscribe["));

        // The manager reports the peer route closed on the carrier; the read side sees the
        // connection error even though no heartbeat update is queued.
        incoming
            .send(Err(paseo_client::ClientError::Closed {
                message: "host_offline: Host peer disconnected".into(),
            }))
            .unwrap();
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("serve retires when the peer route closes")
            .unwrap();
        assert_eq!(recorded.recv().await.unwrap(), "close");
        assert!(updates.send(RemoteHeartbeat::Send(payload(None))).is_err());
    }
}
