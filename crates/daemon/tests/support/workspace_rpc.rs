use std::{path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

struct Offline;

impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude usage request")
    }
}

pub async fn start(home: &Path) -> DaemonHandle {
    let (config, integrations) = offline(home);
    start_daemon_with_integrations(config, integrations)
        .await
        .unwrap()
}

pub fn offline(home: &Path) -> (DaemonConfig, DaemonIntegrations) {
    (
        DaemonConfig {
            paseo_home: home.into(),
            listen: "0".into(),
        },
        DaemonIntegrations {
            network_interfaces: std::sync::Arc::new(paseo_daemon::integrations::OfflineNetworkInterfaces::default()),
            tunnels: Vec::new(),
            gh_program: home.join("nonexistent-gh"),
            ssh_program: "/nonexistent/paseo-tests/ssh".into(),
            glab_program: "/nonexistent/paseo-tests/glab".into(),
            git_poll_interval: Duration::from_secs(60),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            claude_usage: Arc::new(Offline),
        },
    )
}

pub struct Client<S = MaybeTlsStream<tokio::net::TcpStream>> {
    socket: WebSocketStream<S>,
    pub events: Vec<Value>,
}

impl Client {
    pub async fn connect(daemon: &DaemonHandle, permissions: Option<Value>) -> Self {
        Self::connect_with_options(daemon, permissions, true)
            .await
            .0
    }

    pub async fn connect_with_options(
        daemon: &DaemonHandle,
        permissions: Option<Value>,
        owned: bool,
    ) -> (Self, Value) {
        let capabilities = owned.then(|| json!({"owned_subscriptions":true}));
        Self::connect_with_capabilities(daemon, permissions, capabilities).await
    }

    pub async fn connect_with_capabilities(
        daemon: &DaemonHandle,
        permissions: Option<Value>,
        capabilities: Option<Value>,
    ) -> (Self, Value) {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        Self::hello(
            socket,
            uuid::Uuid::new_v4().to_string(),
            permissions,
            capabilities,
        )
        .await
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> Client<S> {
    pub async fn hello(
        socket: WebSocketStream<S>,
        client_id: String,
        permissions: Option<Value>,
        capabilities: Option<Value>,
    ) -> (Self, Value) {
        let mut client = Self {
            socket,
            events: Vec::new(),
        };
        let mut hello =
            json!({"type":"hello","protocolVersion":1,"clientType":"cli","clientId":client_id});
        if let Some(capabilities) = capabilities {
            hello["capabilities"] = capabilities;
        }
        if let Some(permissions) = permissions {
            hello["sessionPermissions"] = permissions;
        }
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        assert_eq!(info["payload"]["status"], "server_info");
        let features = &info["payload"]["features"];
        assert_eq!(features["daemonDiagnostics"], true);
        assert_eq!(features["creationLifecycle"], true);
        assert_eq!(features["entityMetadata"], true);
        (client, info["payload"].clone())
    }

    pub(crate) async fn next(&mut self) -> Value {
        timeout(Duration::from_secs(15), async {
            loop {
                if let Message::Text(text) = self.socket.next().await.unwrap().unwrap() {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    return frame["message"].clone();
                }
            }
        })
        .await
        .expect("session frame")
    }

    pub async fn send_session(&mut self, message: Value) {
        self.socket
            .send(Message::text(
                json!({"type":"session","message":message}).to_string(),
            ))
            .await
            .unwrap();
    }

    pub async fn send_binary(&mut self, bytes: Vec<u8>) {
        self.socket.send(Message::binary(bytes)).await.unwrap();
    }

    pub async fn binary(&mut self) -> Vec<u8> {
        timeout(Duration::from_secs(10), async {
            loop {
                match self.socket.next().await.unwrap().unwrap() {
                    Message::Binary(bytes) => return bytes.to_vec(),
                    Message::Text(text) => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        self.events.push(frame["message"].clone());
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("binary frame")
    }

    pub async fn request(&mut self, mut message: Value, response: &str) -> Value {
        // Workspace creation receipts use the request ID across connections.
        let id = message["requestId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        message["requestId"] = json!(id);
        self.send_session(message).await;
        loop {
            let next = self.next().await;
            if next["payload"]["requestId"] == id {
                assert_eq!(next["type"], response, "{next}");
                return next["payload"].clone();
            }
            self.events.push(next);
        }
    }

    pub async fn event(&mut self, name: &str) -> Value {
        loop {
            if let Some(i) = self.events.iter().position(|event| event["type"] == name) {
                return self.events.remove(i)["payload"].clone();
            }
            let next = self.next().await;
            self.events.push(next);
        }
    }
}
