//! Dedicated heartbeat connections to peer hosts while a remote agent is on screen.
//!
//! The daemon records a source's heartbeat on the connection that sent it. A peer view
//! therefore keeps one routed connection open per host instead of reconnecting for each
//! heartbeat (upstream opens one client per server).
use super::*;
use paseo_protocol::ClientHeartbeatPayload;

/// One update for a peer host's dedicated heartbeat connection.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum RemoteHeartbeat {
    Send(ClientHeartbeatPayload),
    /// Send a last heartbeat without a focused agent, then close the connection.
    Finish(ClientHeartbeatPayload),
}

type Spawn = Box<dyn Fn(String, tokio_mpsc::UnboundedReceiver<RemoteHeartbeat>) + Send>;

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
    pub(super) fn new(connector: ComposerConnector) -> Self {
        Self::with_spawner(Box::new(move |server_id, updates| {
            let connector = connector.clone();
            tokio::spawn(run(connector, server_id, updates));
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
    mut updates: tokio_mpsc::UnboundedReceiver<RemoteHeartbeat>,
) {
    let Ok(mut client) = host_client(&connector, &server_id).await else {
        return;
    };
    if client.server_info().server_id.as_str() != server_id {
        client.close().await;
        return;
    }
    while let Some(update) = updates.recv().await {
        match update {
            RemoteHeartbeat::Send(payload) => {
                if client.send_client_heartbeat(payload).await.is_err() {
                    break;
                }
            }
            RemoteHeartbeat::Finish(payload) => {
                let _ = client.send_client_heartbeat(payload).await;
                break;
            }
        }
    }
    client.close().await;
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
}
