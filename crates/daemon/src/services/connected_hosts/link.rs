use super::*;
use crate::router::{iso8601_utc_from_unix_ms, iso8601_utc_now, unix_time_ms};
use futures_util::{SinkExt, StreamExt};
use paseo_protocol::binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES;
use serde_json::{Value, json};
use std::{sync::Mutex as StdMutex, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Socket = WebSocketStream<Box<dyn Stream>>;
type Handler = mpsc::Sender<Result<Message, Error>>;

fn authentication_failed() -> Error {
    error(
        "authentication_failed",
        "Host rejected the credentials. Replace the connection credentials.",
    )
}

fn offline() -> Error {
    error(
        "host_offline",
        "Cannot reach host. Check the connection; retrying automatically.",
    )
}

pub(crate) struct LiveLink {
    pub(super) version: Option<String>,
    pub(super) permissions: Option<Vec<DaemonPermission>>,
    tx: mpsc::Sender<Message>,
    pending: StdMutex<HashMap<String, oneshot::Sender<Value>>>,
    handlers: StdMutex<HashMap<String, Handler>>,
    down: watch::Sender<Option<Error>>,
}

impl LiveLink {
    fn new(info: ServerInfoStatusPayload, tx: mpsc::Sender<Message>) -> Self {
        Self {
            version: info.version,
            permissions: info.permissions,
            tx,
            pending: Default::default(),
            handlers: Default::default(),
            down: watch::channel(None).0,
        }
    }
    pub(super) fn close(&self, reason: Error) {
        self.down.send_replace(Some(reason));
        self.pending.lock().unwrap().clear();
        self.handlers.lock().unwrap().clear();
    }
    fn receive(&self, frame: Message) {
        let (id, event) = if let Message::Text(text) = &frame {
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                return;
            };
            if value["type"] != "session" {
                return;
            }
            if let Some(response) = correlated_response_identity(&value)
                && let Some(waiter) = self.pending.lock().unwrap().remove(&response.request_id)
            {
                let _ = waiter.send(value["message"].clone());
                return;
            }
            let message = &value["message"];
            let payload = &message["payload"];
            let Some(id) = payload["subscriptionId"].as_str() else {
                return;
            };
            let event = match message["type"].as_str() {
                Some("hosts.route.frame") if payload["binary"] == false => {
                    let Some(data) = payload["data"].as_str() else {
                        return;
                    };
                    Ok(Message::text(data.to_owned()))
                }
                Some("hosts.route.closed") => Err(error(
                    payload["code"].as_str().unwrap_or("host_offline"),
                    payload["message"]
                        .as_str()
                        .unwrap_or("Host transport closed"),
                )),
                _ => return,
            };
            (id.to_owned(), event)
        } else if let Message::Binary(bytes) = frame {
            let Some((id, data)) = decode_host_route_frame(&bytes) else {
                return;
            };
            (id, Ok(Message::binary(data.to_vec())))
        } else {
            return;
        };
        // Never block unrelated routes behind one slow receiver.
        let mut handlers = self.handlers.lock().unwrap();
        if let Some(handler) = handlers.get(&id)
            && handler.try_send(event).is_err()
        {
            handlers.remove(&id);
        }
    }

    pub(crate) fn subscribe_down(&self) -> watch::Receiver<Option<Error>> {
        self.down.subscribe()
    }
    pub(super) fn register(&self, id: &str) -> mpsc::Receiver<Result<Message, Error>> {
        let (tx, rx) = mpsc::channel(256);
        self.handlers.lock().unwrap().insert(id.to_owned(), tx);
        rx
    }
    pub(super) fn unregister(&self, id: &str) {
        self.handlers.lock().unwrap().remove(id);
    }
    pub(crate) async fn send_text(&self, text: String) -> Result<(), Error> {
        self.tx
            .send(Message::text(text))
            .await
            .map_err(|_| offline())
    }
    pub(crate) async fn send_binary(&self, bytes: Vec<u8>) -> Result<(), Error> {
        self.tx
            .send(Message::binary(bytes))
            .await
            .map_err(|_| offline())
    }
    /// Accepts and returns the inner session message, including rpc_error.
    pub(super) async fn request(
        &self,
        mut message: Value,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Value, Error> {
        let id = Uuid::new_v4().to_string();
        message["requestId"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let request = async {
            self.send_text(json!({"type":"session","message":message}).to_string())
                .await?;
            rx.await.map_err(|_| offline())
        };
        let result = tokio::select! {
            result = request => result,
            _ = cancelled => Err(error("host_offline", "Origin session closed or its authority changed")),
            _ = sleep(super::session::CHANNEL_TIMEOUT) => Err(error("host_offline","Host handshake timed out")),
        };
        self.pending.lock().unwrap().remove(&id);
        result
    }
}

impl ConnectedHostsService {
    fn hello(&self, id: &str, password: Option<String>) -> Value {
        let (platform, os) = match std::env::consts::OS {
            "macos" => ("macos", "macOS"),
            "windows" => ("windows", "Windows"),
            "linux" => ("linux", "Linux"),
            _ => ("unknown", ""),
        };
        let mut hello = json!({
            "type":"hello","clientId":format!("host-link-{}-{id}",self.identity.server_id),
            "clientType":"cli","protocolVersion":WS_PROTOCOL_VERSION,"hostLink":true,
            "clientInfo":{"name":self.identity.label,"appKind":"daemon","platform":platform},
            "capabilities":{
                "owned_subscriptions":true,"explicit_event_subscriptions":true,
                "hello_rejection":true,"evolvable_hello_rejection":true,
                "plugin_binary_payloads":true,"agent_active_turn_behaviors":true,
                "projected_subagent_timeline":true,"workspace_setup_blocked":true,
                "workspace_setup_observation":true,"all_providers":true,"reasoning_merge_enum":true,
                "selective_agent_timeline":true,"custom_mode_icons":true,"terminal_reflowable_snapshot":true,
                "provider_subagents":true,"project_updates":true,"compact_provider_snapshots":true,
                "provider_snapshot_references":true,"timeline_replacement_invalidation":true,
                "timeline_notifications":true,"plugin_timeline_items":true,"timeline_provider_switches":true,
                "background_agents":true
            }
        });
        if !os.is_empty() {
            hello["clientInfo"]["osName"] = json!(os);
        }
        if let Some(version) = &self.version {
            hello["appVersion"] = json!(version);
        }
        if let Some(password) = password {
            hello["auth"] = json!({"kind":"password","password":password});
        }
        hello
    }

    async fn dial(
        &self,
        id: &str,
        connection: &str,
    ) -> Result<(Socket, ServerInfoStatusPayload), Error> {
        let target = target::parse(connection)?;
        let mut request = target.url.into_client_request().map_err(|_| offline())?;
        if let Some(headers) = paseo_core::auth::bearer_headers(target.password.as_deref()) {
            for (name, value) in headers {
                let mut header =
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&value)
                        .map_err(|_| offline())?;
                header.set_sensitive(true);
                request.headers_mut().insert(name, header);
            }
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES));
        let host = request.uri().host().ok_or_else(offline)?;
        let port = request
            .uri()
            .port_u16()
            .unwrap_or(if target.tls { 443 } else { 80 });
        let tcp = TcpStream::connect(format!("{host}:{port}"))
            .await
            .map_err(|_| offline())?;
        let stream: Box<dyn Stream> = if target.tls {
            let tls_error = |e: std::io::Error| {
                error(
                    "host_offline",
                    format!("TLS connection to {host}:{port} failed: {e}"),
                )
            };
            let name = paseo_core::tls::server_name(host).map_err(tls_error)?;
            let cfg = match &self.tls_config {
                Some(cfg) => Arc::clone(cfg),
                None => paseo_core::tls::client_config().map_err(tls_error)?,
            };
            Box::new(
                tokio_rustls::TlsConnector::from(cfg)
                    .connect(name, tcp)
                    .await
                    .map_err(tls_error)?,
            )
        } else {
            Box::new(tcp)
        };
        let (mut socket, _) = client_async_with_config(request, stream, Some(config))
            .await
            .map_err(|_| offline())?;
        socket
            .send(Message::text(self.hello(id, target.password).to_string()))
            .await
            .map_err(|_| offline())?;
        while let Some(Ok(frame)) = socket.next().await {
            let text = match frame {
                Message::Text(text) => text,
                Message::Close(Some(close)) if u16::from(close.code) == 4401 => {
                    return Err(authentication_failed());
                }
                _ => continue,
            };
            let value: Value = serde_json::from_str(&text).map_err(|_| offline())?;
            if value["type"] == "hello.rejected" {
                return Err(authentication_failed());
            }
            if value["type"] == "session"
                && value["message"]["type"] == "status"
                && value["message"]["payload"]["status"] == "server_info"
            {
                let info = serde_json::from_value(value["message"]["payload"].clone())
                    .map_err(|_| error("host_offline", "No daemon identity received"))?;
                return Ok((socket, info));
            }
        }
        Err(offline())
    }

    async fn accept(
        &self,
        id: &str,
        info: ServerInfoStatusPayload,
        tx: mpsc::Sender<Message>,
    ) -> Result<Arc<LiveLink>, Error> {
        let mut state = self.writable().await?;
        let index = state.index(id)?;
        let server = info.server_id.as_str();
        if let Some(pin) = &state.rows[index].host.server_id.0 {
            if pin != server {
                return Err(error(
                    "server_id_mismatch",
                    "Daemon identity changed. Verify the destination and explicitly replace its identity.",
                ));
            }
        } else {
            let mut rows = state.rows.clone();
            rows[index].host.server_id.0 = Some(server.into());
            self.commit(&mut state, rows).await?;
            self.changed(&state);
        }
        if server == self.identity.server_id {
            return Err(error(
                "self_host",
                "This connection reaches this daemon. Remove it or replace the connection.",
            ));
        }
        if state.rows[..index]
            .iter()
            .any(|row| row.host.server_id.0.as_deref() == Some(server))
        {
            return Err(error(
                "duplicate_host",
                "Another registration already owns this daemon. Remove the duplicate registration.",
            ));
        }
        if !info.features.as_ref().is_some_and(|features| {
            ["connectedHosts", "hostMultiplexing"]
                .iter()
                .all(|key| features.get(*key) == Some(&Value::Bool(true)))
        }) {
            return Err(error(
                "unsupported_capability",
                "Update the destination daemon to use connected hosts; retrying automatically.",
            ));
        }
        let mut rows = state.rows.clone();
        let host = &mut rows[index].host;
        host.status = HostStatus::Online;
        host.last_online_at.0 = Some(iso8601_utc_now());
        host.error.0 = None;
        host.next_retry_at.0 = None;
        self.commit(&mut state, rows).await?;
        let link = Arc::new(LiveLink::new(info, tx));
        state.live.insert(id.into(), link.clone());
        self.changed(&state);
        Ok(link)
    }

    async fn connect(&self, id: &str, connection: &str) -> Result<(), Error> {
        let (mut socket, info) = timeout(Duration::from_secs(10), self.dial(id, connection))
            .await
            .map_err(|_| offline())??;
        let (tx, mut rx) = mpsc::channel(256);
        let link = self.accept(id, info, tx).await?;
        loop {
            tokio::select! {
                incoming=socket.next()=>match incoming{
                    Some(Ok(Message::Close(Some(close)))) if u16::from(close.code) == 4401 => return Err(authentication_failed()),
                    Some(Ok(Message::Close(_)))|None|Some(Err(_))=>return Ok(()),
                    Some(Ok(message))=>link.receive(message),
                },
                Some(message)=rx.recv()=>if socket.send(message).await.is_err(){return Ok(())},
            }
        }
    }

    pub(super) async fn run(self: Arc<Self>, id: String, connection: String) {
        let mut backoff = 1500;
        loop {
            let failure = match self.connect(&id, &connection).await {
                Ok(()) => {
                    backoff = 1500;
                    offline()
                }
                Err(e) => e,
            };
            let terminal = matches!(
                failure.code.as_str(),
                "server_id_mismatch"
                    | "self_host"
                    | "duplicate_host"
                    | "authentication_failed"
                    | "invalid_connection"
            );
            {
                let mut state = self.state.lock().await;
                let Ok(index) = state.index(&id) else { return };
                if let Some(link) = state.live.remove(&id) {
                    let server = state.rows[index]
                        .host
                        .server_id
                        .0
                        .as_deref()
                        .unwrap_or(id.as_str());
                    link.close(error("host_offline", format!("Host {server} disconnected")));
                }
                let host = &mut state.rows[index].host;
                host.status = if terminal {
                    HostStatus::Error
                } else {
                    HostStatus::Offline
                };
                host.error.0 = Some(failure);
                host.next_retry_at.0 =
                    (!terminal).then(|| iso8601_utc_from_unix_ms(unix_time_ms() + backoff));
                self.changed(&state);
            }
            if terminal {
                return;
            }
            sleep(Duration::from_millis(backoff as u64)).await;
            backoff = (backoff * 2).min(30000);
            let mut state = self.state.lock().await;
            let Ok(index) = state.index(&id) else { return };
            state.rows[index].reset();
            self.changed(&state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn correlation_and_route_delivery() {
        let info =
            serde_json::from_value(json!({"status":"server_info","serverId":"remote"})).unwrap();
        let (tx, mut frames) = mpsc::channel(8);
        let link = LiveLink::new(info, tx);
        let mut down = link.subscribe_down();
        let mut received = link.register("r");
        let event=Message::text(json!({"type":"session","message":{"type":"hosts.route.frame","payload":{"subscriptionId":"r","binary":false,"data":"inner"}}}).to_string());
        let binary = Message::binary(encode_host_route_frame("r", &[0, 255]).unwrap());
        let (response, ()) = tokio::join!(
            link.request(
                json!({"type":"hosts.link.open.request","channelId":"c"}),
                std::future::pending()
            ),
            async {
                let frame = frames.recv().await.unwrap();
                let sent: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                link.receive(event.clone());
                link.receive(binary.clone());
                link.receive(Message::text(json!({"type":"session","message":{"type":"hosts.link.open.response","payload":{"requestId":sent["message"]["requestId"],"routeId":"r"}}}).to_string()));
            }
        );
        assert_eq!(response.unwrap()["payload"]["routeId"], "r");
        assert_eq!(
            received.try_recv().unwrap().unwrap(),
            Message::text("inner")
        );
        assert_eq!(
            received.try_recv().unwrap().unwrap(),
            Message::binary(vec![0, 255])
        );
        link.unregister("r");
        link.receive(event);
        assert!(received.try_recv().is_err());
        link.close(offline());
        assert!(down.has_changed().unwrap());
        assert_eq!(
            down.borrow_and_update().as_ref().unwrap().code,
            "host_offline"
        );
    }
}
