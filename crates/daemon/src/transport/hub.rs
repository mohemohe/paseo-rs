//! Keeps the connection to the Hub of the daemon (upstream `relationship-remote`). The daemon
//! dials out, and then serves the Hub like any other client.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _, sink, stream};
use paseo_relay::{DialError, WebSocket, dial_request};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout_at};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::{DaemonSignals, SessionAdmission, run_session};
use crate::services::DaemonServices;
use crate::services::clients::Peer;
use crate::services::hub::{Active, Ended, Lifecycle, Next};

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(10);
const PONG_TIMEOUT: Duration = Duration::from_secs(45);
const SESSION_PROTOCOL: &str = "x-paseo-session-protocol";
const ABNORMAL: u16 = 1006;

pub(super) struct Hub {
    pub(super) services: Arc<DaemonServices>,
    pub(super) signals: DaemonSignals,
    pub(super) hello_timeout: Duration,
    pub(super) connections: Arc<AsyncMutex<JoinSet<()>>>,
    pub(super) websocket_config: WebSocketConfig,
}

/// Waits until something else than `generation` counts.
async fn superseded(lifecycle: &mut watch::Receiver<Lifecycle>, generation: u64) {
    if lifecycle
        .wait_for(|lifecycle| lifecycle.generation != generation)
        .await
        .is_err()
    {
        std::future::pending().await
    }
}

fn request(active: &Active) -> Result<Request, String> {
    let invalid = |_| "The credential of the Hub is not valid".to_owned();
    let mut request = active
        .web_socket_url()
        .into_client_request()
        .map_err(|error| error.to_string())?;
    let bearer = format!("Bearer {}", active.credential.secret);
    for (name, value) in [
        ("authorization", bearer.as_str()),
        ("x-paseo-daemon-id", &active.relationship.daemon_id),
        (SESSION_PROTOCOL, "1"),
    ] {
        let value = HeaderValue::from_str(value).map_err(invalid)?;
        request.headers_mut().insert(name, value);
    }
    Ok(request)
}

impl Hub {
    pub(super) async fn run(self) {
        let mut shutdown = self.signals.shutdown.clone();
        tokio::select! {
            _ = shutdown.wait_for(|down| *down) => {}
            () = self.follow() => {}
        }
    }

    async fn follow(&self) {
        let mut lifecycle = self.services.hub.lifecycle();
        loop {
            let driven = lifecycle.wait_for(|lifecycle| lifecycle.driven).await;
            let Ok(generation) = driven.map(|lifecycle| lifecycle.generation) else {
                return;
            };
            self.drive(generation, &mut lifecycle).await;
            superseded(&mut lifecycle, generation).await;
        }
    }

    async fn drive(&self, generation: u64, lifecycle: &mut watch::Receiver<Lifecycle>) {
        let hub = &self.services.hub;
        while let Some((delay, next)) = hub.next(generation) {
            if !delay.is_zero() {
                tokio::select! {
                    () = superseded(lifecycle, generation) => return,
                    () = sleep(delay) => {}
                }
            }
            match next {
                // Runs to its end: whoever ends the relationship waits for it.
                Next::Enroll(pending) => {
                    if let Err(error) = hub.enroll(&pending, generation).await {
                        tracing::warn!(?error, "Discarded a rejected Hub enrollment");
                    }
                }
                Next::Connect(active) => {
                    let ended = tokio::select! {
                        () = superseded(lifecycle, generation) => return,
                        ended = self.connect(&active, generation) => ended,
                    };
                    if let Ended::Failed(error) = &ended {
                        tracing::warn!(%error, "Disconnected from the Hub");
                    }
                    hub.ended(generation, ended);
                }
            }
        }
    }

    /// Ends the session when it is dropped.
    async fn connect(&self, active: &Active, generation: u64) -> Ended {
        let request = match request(active) {
            Ok(request) => request,
            Err(error) => return Ended::Failed(error),
        };
        match dial_request(request, DIAL_TIMEOUT, self.websocket_config).await {
            Err(DialError::Refused(status)) => Ended::Refused(status),
            Err(DialError::Failed(error)) => Ended::Failed(error),
            Ok((socket, response)) => {
                if !self.services.hub.connected(generation) {
                    return Ended::Closed(ABNORMAL, String::new());
                }
                tracing::info!(
                    origin = active.relationship.hub_origin,
                    "Connected to the Hub"
                );
                self.serve(active, socket, &response).await
            }
        }
    }

    async fn serve(&self, active: &Active, socket: WebSocket, response: &Response) -> Ended {
        let (writer, reader) = socket.split();
        let writer = Arc::new(AsyncMutex::new(writer));
        let ponged = Arc::new(Mutex::new(Instant::now()));
        let ended = Arc::new(Mutex::new(None));
        let (heard, seen) = (Arc::clone(&ponged), Arc::clone(&ended));
        let reader = reader.inspect(move |message| match message {
            Ok(Message::Pong(_)) => *heard.lock().expect("pong poisoned") = Instant::now(),
            Ok(Message::Close(frame)) => {
                let (code, reason) = frame.as_ref().map_or((1005, String::new()), |frame| {
                    (frame.code.into(), frame.reason.to_string())
                });
                *seen.lock().expect("end poisoned") = Some(Ended::Closed(code, reason));
            }
            Ok(_)
            | Err(WsError::ConnectionClosed | WsError::AlreadyClosed | WsError::Protocol(_)) => {}
            Err(error) => {
                *seen.lock().expect("end poisoned") = Some(Ended::Failed(error.to_string()));
            }
        });
        // An older Hub does not introduce itself.
        let introduces_itself = response
            .headers()
            .get(SESSION_PROTOCOL)
            .is_some_and(|version| version == "1");
        let hello = (!introduces_itself).then(|| {
            let client_id = format!("hub:{}", active.relationship.daemon_id);
            let hello = json!({"type": "hello", "clientId": client_id, "clientType": "hub",
                "protocolVersion": 1});
            Ok(Message::text(hello.to_string()))
        });
        let (stop, stopped) = oneshot::channel::<()>();
        let reader = stream::iter(hello).chain(reader).take_until(stopped);
        let sender = Arc::clone(&writer);
        let sender = sink::unfold(sender, |sender, message| async move {
            sender.lock().await.send(message).await?;
            Ok::<_, WsError>(sender)
        });
        let (done, is_done) = oneshot::channel();
        let session = run_session(
            Box::pin(reader),
            Box::pin(sender),
            self.services.shared_server_info(),
            Arc::clone(&self.services),
            self.signals.clone(),
            self.hello_timeout,
            SessionAdmission {
                peer: Peer::Hub,
                hub: Some(active.principal_id()),
                ..Default::default()
            },
        );
        {
            let mut connections = self.connections.lock().await;
            while connections.try_join_next().is_some() {}
            connections.spawn(async move {
                session.await;
                let _ = done.send(());
            });
        }
        let heartbeat = async {
            let mut ticks = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let deadline = *ponged.lock().expect("pong poisoned") + PONG_TIMEOUT;
                let ping = async {
                    let mut writer = writer.lock().await;
                    writer.send(Message::Ping(Default::default())).await
                };
                match timeout_at(deadline, ping).await {
                    Ok(Ok(())) if Instant::now() < deadline => {}
                    Ok(Err(error)) => return error.to_string(),
                    _ => return "Hub WebSocket heartbeat timed out".to_owned(),
                }
            }
        };
        let failed = tokio::select! {
            biased;
            _ = is_done => None,
            error = heartbeat => Some(Ended::Failed(error)),
        };
        drop(stop);
        failed
            .or_else(|| ended.lock().expect("end poisoned").take())
            .unwrap_or_else(|| Ended::Closed(ABNORMAL, String::new()))
    }
}
