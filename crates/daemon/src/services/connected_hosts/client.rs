//! Sessions this daemon opens on a connected host for its own agents and tools (upstream
//! `createToolHosts`). Each lasts for one operation or observation and never reconnects.
use super::route::{disconnected, open_channel, server_info, vouch};
use super::session::CHANNEL_TIMEOUT;
use super::*;
use serde_json::{Value, json};
use std::{collections::VecDeque, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc, watch},
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const SOURCE: &str = "mcp";

/// Closes its end of the link when the session is over, also halfway through opening it.
struct Channel {
    link: Arc<LiveLink>,
    scope: String,
    route: Option<String>,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Channel {
    fn drop(&mut self) {
        let close = match &self.route {
            Some(route) => {
                self.link.unregister(route);
                json!({"type":"hosts.route.close.request","routeId":route})
            }
            None => json!({"type":"hosts.route.close.request","scopeId":self.scope}),
        };
        let link = Arc::clone(&self.link);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let close = json!({"type":"session","message":close}).to_string();
                let _ = link.send_text(close).await;
            });
        }
    }
}

pub(crate) struct HostClient {
    server: String,
    channel: Channel,
    route: String,
    flow_control: bool,
    incoming: mpsc::Receiver<Result<Message, Error>>,
    down: watch::Receiver<Option<Error>>,
    sequence: u64,
    info: Value,
    /// Updates that came in while a request waited for its answer.
    updates: VecDeque<Value>,
}

impl ConnectedHostsService {
    /// This daemon and the hosts it is connected to.
    pub(crate) async fn tool_directory(&self) -> Result<HostDirectory, Error> {
        if self.load_failed {
            return Err(unexpected());
        }
        Ok(self.directory(&*self.state.lock().await))
    }

    /// Whether the host was taken off the list, rather than being out of reach.
    pub(crate) async fn removed(&self, server: &str) -> bool {
        self.tool_directory().await.is_ok_and(|directory| {
            let mut hosts = directory.hosts.iter();
            !hosts.any(|host| host.server_id.0.as_deref() == Some(server))
        })
    }

    /// Opens a session with at most `permissions`, which the host bounds by its own.
    pub(crate) async fn open_session(
        &self,
        server: &str,
        permissions: &[DaemonPermission],
    ) -> Result<HostClient, Error> {
        let (_, link) = self.lookup(server).await?;
        let slot = Arc::clone(&self.route_slots)
            .try_acquire_owned()
            .map_err(|_| error("resource_limit", "Too many routed sessions"))?;
        let down = link.subscribe_down();
        let mut channel = Channel {
            link,
            scope: Uuid::new_v4().to_string(),
            route: None,
            _slot: slot,
        };
        let opened = open_channel(&channel.link, &channel.scope, std::future::pending()).await?;
        channel.route = Some(opened.route_id.clone());
        let mut client = HostClient {
            server: server.to_owned(),
            incoming: channel.link.register(&opened.route_id),
            route: opened.route_id,
            flow_control: opened.flow_control == Some(true),
            channel,
            down,
            sequence: 0,
            info: Value::Null,
            updates: VecDeque::new(),
        };
        let mut hello = json!({
            "type":"hello","clientType":"cli","protocolVersion":WS_PROTOCOL_VERSION,
            "capabilities":{
                "owned_subscriptions":true,"explicit_event_subscriptions":true,
                "hello_rejection":true,"evolvable_hello_rejection":true,
                "agent_active_turn_behaviors":true,"selective_agent_timeline":true,
                "all_providers":true,"reasoning_merge_enum":true,"custom_mode_icons":true,
                "timeline_notifications":true,"plugin_timeline_items":true,
                "timeline_provider_switches":true,"timeline_replacement_invalidation":true,
                "background_agents":true,"workspace_waiting_status":true,
                PROJECTLESS_WORKSPACES_CAPABILITY:true
            }
        });
        let identity = [
            &self.identity.server_id,
            SOURCE,
            SOURCE,
            &client.channel.scope,
        ];
        vouch(&mut hello, identity, json!(permissions));
        client.write(&hello).await?;
        let greeting = async {
            loop {
                let frame = client.frame().await?;
                if let Some(info) = server_info(&frame, server)? {
                    return Ok(info);
                }
            }
        };
        client.info = timeout(CHANNEL_TIMEOUT, greeting)
            .await
            .map_err(|_| error("host_offline", "Host handshake timed out"))??;
        Ok(client)
    }
}

impl HostClient {
    pub(crate) fn supports(&self, feature: &str) -> bool {
        self.info["features"][feature] == true
    }

    async fn write(&self, data: &Value) -> Result<(), Error> {
        let message = json!({
            "type":"hosts.route.frame.request","routeId":self.route,
            "data":data.to_string(),"binary":false,
        });
        self.send_link(message).await
    }

    async fn send_link(&self, message: Value) -> Result<(), Error> {
        let frame = json!({"type":"session","message":message}).to_string();
        self.channel.link.send_text(frame).await
    }

    async fn frame(&mut self) -> Result<Message, Error> {
        let frame = tokio::select! {
            biased;
            frame = self.incoming.recv() => frame,
            _ = async { let _ = self.down.wait_for(Option::is_some).await; } => None,
        };
        let Some(frame) = frame else {
            let reason = self.down.borrow().clone();
            return Err(reason.unwrap_or_else(|| disconnected(&self.server)));
        };
        let frame = frame?;
        self.sequence += 1;
        if self.flow_control {
            let ack = json!({
                "type":"hosts.link.ack.request","routeId":self.route,"sequence":self.sequence,
            });
            self.send_link(ack).await?;
        }
        Ok(frame)
    }

    async fn message(&mut self) -> Result<Value, Error> {
        loop {
            if let Message::Text(text) = self.frame().await?
                && let Ok(mut value) = serde_json::from_str::<Value>(&text)
                && value["type"] == "session"
            {
                return Ok(value["message"].take());
            }
        }
    }

    /// The payload that answers a request.
    pub(crate) async fn request(&mut self, message: Value) -> Result<Value, Error> {
        self.request_within(message, REQUEST_TIMEOUT).await
    }

    pub(crate) async fn request_within(
        &mut self,
        message: Value,
        limit: Duration,
    ) -> Result<Value, Error> {
        timeout(limit, self.request_unbounded(message))
            .await
            .unwrap_or_else(|_| {
                let text = format!("Host {} did not answer in time", self.server);
                Err(error("timeout", text))
            })
    }

    /// Waits for as long as the host is there. Creating something can take its time, and asking
    /// again could create it twice.
    pub(crate) async fn request_unbounded(&mut self, mut message: Value) -> Result<Value, Error> {
        let id = Uuid::new_v4().to_string();
        message["requestId"] = json!(id);
        self.write(&json!({"type":"session","message":message}))
            .await?;
        loop {
            let mut reply = self.message().await?;
            let kind = reply["type"].as_str().unwrap_or_default();
            if matches!(kind, "agent_stream" | "agent_update") {
                self.updates.push_back(reply);
            } else if reply["payload"]["requestId"] != *id || !is_response_message_type(kind) {
                continue;
            } else if kind == "rpc_error" {
                let payload = &reply["payload"];
                return Err(error(
                    payload["code"].as_str().unwrap_or_default(),
                    payload["error"].as_str().unwrap_or("The host refused"),
                ));
            } else {
                return Ok(reply["payload"].take());
            }
        }
    }

    /// The next `agent_stream` or `agent_update` of what this session subscribed to.
    pub(crate) async fn update(&mut self) -> Result<Value, Error> {
        if let Some(update) = self.updates.pop_front() {
            return Ok(update);
        }
        loop {
            let message = self.message().await?;
            if matches!(
                message["type"].as_str(),
                Some("agent_stream" | "agent_update")
            ) {
                return Ok(message);
            }
        }
    }
}
