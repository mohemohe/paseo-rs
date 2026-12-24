//! Waits for clients at a relay (upstream `relay-transport`, `relay-runtime` and
//! `secure-relay-ingress`).
//!
//! The daemon keeps one control connection to the relay, which tells it about clients. It meets
//! each client on a connection of its own, which it secures before the client says anything.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use paseo_relay::{Settings, Socket, WebSocket, daemon_url, dial};
use serde::Deserialize;
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::{DaemonSignals, SessionAdmission, run_session};
use crate::router::unix_time_ms;
use crate::services::DaemonServices;
use crate::services::clients::Peer;

const PING_INTERVAL: Duration = Duration::from_secs(10);
const STALE: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RETRY_SECS: u64 = 30;

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
enum Control {
    Sync { connection_ids: Vec<String> },
    Connected { connection_id: String },
    Disconnected { connection_id: String },
    Ping,
    Pong,
}

/// The clients of the relay. Dropping the sender of one ends its connection.
type Clients = HashMap<String, oneshot::Sender<()>>;

#[derive(Clone)]
pub(super) struct Relay {
    pub(super) settings: Settings,
    pub(super) services: Arc<DaemonServices>,
    pub(super) signals: DaemonSignals,
    pub(super) hello_timeout: Duration,
    pub(super) connections: Arc<AsyncMutex<JoinSet<()>>>,
    pub(super) websocket_config: WebSocketConfig,
}

impl Relay {
    /// Runs until it is dropped.
    pub(super) async fn run(self, mut enabled: watch::Receiver<bool>) {
        while enabled.wait_for(|enabled| *enabled).await.is_ok() {
            tokio::select! {
                off = enabled.wait_for(|enabled| !*enabled) => if off.is_err() { return },
                () = self.wait_for_clients() => {}
            }
        }
    }

    fn url(&self, connection_id: Option<&str>) -> Result<String, String> {
        let Settings {
            endpoint, use_tls, ..
        } = &self.settings;
        let server_id = self.services.server_info().server_id.as_str();
        daemon_url(endpoint, *use_tls, server_id, connection_id)
            .ok_or_else(|| format!("invalid relay endpoint: {endpoint}"))
    }

    async fn dial(&self, connection_id: Option<&str>) -> Result<WebSocket, String> {
        dial(&self.url(connection_id)?, None, self.websocket_config).await
    }

    async fn wait_for_clients(&self) {
        // Clients outlive the control connection that announced them.
        let mut clients = Clients::new();
        let mut attempt = 0;
        loop {
            let error = match self.control(&mut clients, &mut attempt).await {
                Ok(never) => match never {},
                Err(error) => error,
            };
            attempt += 1;
            let retry = Duration::from_secs(attempt.min(MAX_RETRY_SECS));
            tracing::warn!(%error, ?retry, "Disconnected from the relay");
            sleep(retry).await;
        }
    }

    async fn control(
        &self,
        clients: &mut Clients,
        attempt: &mut u64,
    ) -> Result<std::convert::Infallible, String> {
        let mut socket = self.dial(None).await?;
        let mut ping = interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        let ready_by = heard + READY_TIMEOUT;
        let mut ready = false;
        loop {
            let message = tokio::select! {
                () = sleep_until(ready_by), if !ready => {
                    return Err("the relay does not answer".to_owned());
                }
                _ = ping.tick() => {
                    // A dropped connection may never say so itself.
                    if heard.elapsed() > STALE {
                        return Err("the relay went silent".to_owned());
                    }
                    let ping = Message::Ping(Default::default());
                    socket.send(ping).await.map_err(|error| error.to_string())?;
                    continue;
                }
                message = socket.next() => match message {
                    Some(Ok(Message::Close(frame))) => {
                        let reason = frame.map(|frame| format!(": {frame}")).unwrap_or_default();
                        return Err(format!("the relay closed the connection{reason}"));
                    }
                    Some(Ok(message)) => message,
                    Some(Err(error)) => return Err(error.to_string()),
                    None => return Err("the relay closed the connection".to_owned()),
                },
            };
            heard = Instant::now();
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(control) = serde_json::from_str(&text) else {
                continue;
            };
            if !std::mem::replace(&mut ready, true) {
                *attempt = 0;
                tracing::info!(endpoint = self.settings.endpoint, "Waiting at the relay");
            }
            match control {
                Control::Ping => {
                    let pong = serde_json::json!({"type": "pong", "ts": unix_time_ms()});
                    let pong = Message::text(pong.to_string());
                    socket.send(pong).await.map_err(|error| error.to_string())?;
                }
                Control::Pong => {}
                Control::Sync { connection_ids } => {
                    for id in connection_ids {
                        self.meet(clients, id.trim()).await;
                    }
                }
                Control::Connected { connection_id } => {
                    self.meet(clients, connection_id.trim()).await;
                }
                Control::Disconnected { connection_id } => {
                    clients.remove(connection_id.trim());
                }
            }
        }
    }

    async fn meet(&self, clients: &mut Clients, id: &str) {
        clients.retain(|_, gone| !gone.is_closed());
        if id.is_empty() || clients.contains_key(id) {
            return;
        }
        let (gone, is_gone) = oneshot::channel();
        clients.insert(id.to_owned(), gone);
        let mut connections = self.connections.lock().await;
        while connections.try_join_next().is_some() {}
        connections.spawn(self.clone().serve(id.to_owned(), is_gone));
    }

    async fn serve(self, id: String, mut gone: oneshot::Receiver<()>) {
        let secured = async {
            let socket = self.dial(Some(&id)).await?;
            Socket::accept(socket, &self.services.password.access.keys)
                .await
                .map_err(|error| error.to_string())
        };
        let socket = tokio::select! {
            _ = &mut gone => return,
            secured = secured => match secured {
                Ok(socket) => socket,
                Err(error) => {
                    tracing::warn!(%error, "Refused a client of the relay");
                    return;
                }
            },
        };
        let (writer, reader) = socket.split();
        let admission = SessionAdmission {
            peer: Peer::Relay,
            ..Default::default()
        };
        run_session(
            Box::pin(reader.take_until(gone)),
            writer,
            self.services.shared_server_info(),
            self.services,
            self.signals,
            self.hello_timeout,
            admission,
        )
        .await;
    }
}
