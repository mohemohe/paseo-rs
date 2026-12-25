use super::session::{self, CHANNEL_TIMEOUT, Endpoint};
use super::*;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;

const OPEN: &str = "hosts.route.open.request";

impl ConnectedHostsService {
    pub(crate) async fn open_route(&self, ctx: &SessionContext, p: HostsRouteOpenRequestPayload) {
        match self.prepare_route(ctx, &p).await {
            Ok(route) => {
                // The network round trip must not stall the caller's other channels.
                tokio::spawn(route.run(p.request_id));
            }
            Err(e) => fail(ctx, p.request_id, OPEN, e).await,
        }
    }

    async fn prepare_route(
        &self,
        ctx: &SessionContext,
        p: &HostsRouteOpenRequestPayload,
    ) -> Result<Route, Error> {
        if ctx.hosts.routed() {
            return Err(error(
                "unsupported_capability",
                "Connected hosts support one hop. Connect to the managing daemon to select a host.",
            ));
        }
        ctx.hosts.check_limit(true)?;
        let (_, link) = self.lookup(&p.server_id).await?;
        let slot = self
            .route_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| error("resource_limit", "Too many routed sessions"))?;
        let endpoint = ctx
            .hosts
            .begin(ctx, &p.request_id, p.scope_id.clone(), Some(slot))?;
        Ok(Route {
            endpoint,
            link,
            server: p.server_id.clone(),
            scope: p.scope_id.clone(),
            manager: self.identity.server_id.clone(),
            phase: Phase::Hello,
        })
    }
}

#[derive(PartialEq)]
enum Phase {
    Hello,
    ServerInfo,
    Verified,
}

struct Route {
    endpoint: Endpoint,
    link: Arc<LiveLink>,
    server: String,
    manager: String,
    scope: String,
    phase: Phase,
}

impl Route {
    async fn run(mut self, request_id: String) {
        let deadline = Instant::now() + CHANNEL_TIMEOUT;
        let channel = Uuid::new_v4().to_string();
        let mut disconnect = self.endpoint.ctx.disconnect_watch();
        // Before the open response the caller only knows the scope. A scope
        // cancellation drops the sender and cancels the pending link request.
        let cancelled = async {
            tokio::select! {
                _ = disconnect.wait_for(|closed| *closed) => (),
                _ = self.endpoint.input.recv() => (),
            }
        };
        let opened = open_channel(&self.link, &channel, cancelled).await;
        let id = &self.endpoint.id;
        let ctx = &self.endpoint.ctx;
        let remote = match opened {
            Ok(response) => response,
            Err(e) => {
                if !self.endpoint.input.is_closed() {
                    fail(ctx, request_id, OPEN, e).await;
                }
                session::release(ctx, id, None).await;
                let _ = self
                    .send(json!({"type":"hosts.route.close.request","scopeId":channel}))
                    .await;
                return;
            }
        };
        let response = SessionOutboundMessage::HostsRouteOpenResponse {
            payload: Box::new(HostsRouteOpenResponsePayload {
                request_id,
                route_id: id.clone(),
            }),
        };
        let failure = if ctx.subscription_outbound(id).send_session(response).await {
            self.forward(&remote, deadline).await.err()
        } else {
            None
        };
        self.link.unregister(&remote.route_id);
        session::release(&self.endpoint.ctx, &self.endpoint.id, failure).await;
        let _ = self
            .send(json!({"type":"hosts.route.close.request","routeId":remote.route_id}))
            .await;
    }

    async fn send(&self, message: Value) -> Result<(), Error> {
        self.link
            .send_text(json!({"type":"session","message":message}).to_string())
            .await
    }

    async fn forward(
        &mut self,
        remote: &HostsLinkOpenResponsePayload,
        deadline: Instant,
    ) -> Result<(), Error> {
        let mut incoming = self.link.register(&remote.route_id);
        let mut down = self.link.subscribe_down();
        let mut disconnect = self.endpoint.ctx.disconnect_watch();
        let mut sequence = 0u64;
        let failure = loop {
            tokio::select! {
                _ = async { let _ = disconnect.wait_for(|v| *v).await; } => return Ok(()),
                _ = async { let _ = down.wait_for(Option::is_some).await; } => {
                    break down.borrow().clone().unwrap_or_else(|| self.disconnected());
                }
                _ = sleep_until(deadline), if self.phase != Phase::Verified => {
                    return Err(error("host_offline","Host handshake timed out"));
                }
                frame = self.endpoint.input.recv() => {
                    let Some(frame) = frame else { return Ok(()) };
                    if self.endpoint.input.is_closed() { return Ok(()); }
                    if let Err(err) = self.send_frame(&remote.route_id,frame).await { break err; }
                }
                event = incoming.recv() => {
                    let Some(event) = event else {
                        return Err(down.borrow().clone().unwrap_or_else(|| error("resource_limit","The receiving client cannot keep up with host output")));
                    };
                    self.forward_reply(event?).await?;
                    sequence += 1;
                    if remote.flow_control == Some(true) && down.borrow().is_none()
                        && let Err(err) = self.send(json!({"type":"hosts.link.ack.request","routeId":remote.route_id,"sequence":sequence})).await {
                        break err;
                    }
                }
            }
        };
        // EOF can race both the down notification and a failed write. Deliver
        // buffered replies in order without sending ACKs on the dead link.
        while let Ok(event) = incoming.try_recv() {
            self.forward_reply(event?).await?;
        }
        Err(down.borrow().clone().unwrap_or(failure))
    }

    async fn forward_reply(&mut self, frame: Message) -> Result<(), Error> {
        if self.phase == Phase::Verified || self.verify(&frame)? {
            session::output(&self.endpoint.ctx, &self.endpoint.id, frame, false).await?;
        }
        Ok(())
    }

    async fn send_frame(&mut self, id: &str, frame: Message) -> Result<(), Error> {
        let frame = match self.phase {
            Phase::Hello => self.hello(frame)?,
            Phase::ServerInfo => {
                return Err(error("host_offline", "Host identity has not been verified"));
            }
            Phase::Verified => frame,
        };
        match frame {
            Message::Text(data) => self.send(json!({
                "type":"hosts.route.frame.request", "routeId":id, "data":data.as_str(), "binary":false
            })).await,
            Message::Binary(bytes) => {
                let data = encode_host_route_frame(id,&bytes)
                    .ok_or_else(|| error("resource_limit","Host input buffer limit reached"))?;
                self.link.send_binary(data).await
            }
            _ => Err(unexpected()),
        }
    }

    fn hello(&mut self, frame: Message) -> Result<Message, Error> {
        let invalid = || error("invalid_message", "Expected hello");
        let Message::Text(text) = frame else {
            return Err(invalid());
        };
        let mut hello: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
        if hello["type"] == "tunnel_hello"
            && hello["ticket"].as_str().is_some_and(|t| !t.is_empty())
        {
            self.phase = Phase::Verified;
            return Ok(Message::Text(text));
        }
        if hello["type"] != "hello" {
            return Err(invalid());
        }
        let ctx = &self.endpoint.ctx;
        vouch(
            &mut hello,
            [
                &self.manager,
                ctx.hosts.source(),
                ctx.hosts.session_id(),
                &self.scope,
            ],
            json!(ctx.host_identity().1),
        );
        // This daemon authenticates to the host, not its client.
        for proof in ["auth", "device", "invite"] {
            hello.as_object_mut().unwrap().remove(proof);
        }
        self.phase = Phase::ServerInfo;
        Ok(Message::text(hello.to_string()))
    }

    fn disconnected(&self) -> Error {
        disconnected(&self.server)
    }

    fn verify(&mut self, frame: &Message) -> Result<bool, Error> {
        let verified = server_info(frame, &self.server)?.is_some();
        if verified {
            self.phase = Phase::Verified;
        }
        Ok(verified)
    }
}

pub(super) fn disconnected(server: &str) -> Error {
    error("host_offline", format!("Host {server} disconnected"))
}

/// Asks a host for a channel of its link.
pub(super) async fn open_channel(
    link: &LiveLink,
    channel: &str,
    cancelled: impl Future<Output = ()>,
) -> Result<HostsLinkOpenResponsePayload, Error> {
    let request = json!({"type":"hosts.link.open.request","channelId":channel,"flowControl":true});
    let mut message = link.request(request, cancelled).await?;
    let payload = message["payload"].take();
    match message["type"].as_str() {
        Some("hosts.link.open.response") => {
            serde_json::from_value(payload).map_err(|_| unexpected())
        }
        Some("rpc_error") => Err(error(
            payload["code"].as_str().unwrap_or("host_offline"),
            payload["error"]
                .as_str()
                .unwrap_or("Could not admit host channel"),
        )),
        _ => Err(unexpected()),
    }
}

/// Has this daemon answer for whoever speaks in a session: `[manager, source, session, scope]`.
pub(super) fn vouch(hello: &mut Value, identity: [&str; 4], permissions: Value) {
    let [manager, source, ..] = identity;
    hello["clientId"] = json!(session::identity("route", &identity));
    hello["routed"] = json!(true);
    hello["producer"] = json!({"serverId":manager,"sourceId":source});
    hello["sessionPermissions"] = permissions;
}

/// What the host says about itself, once `frame` is that and the host is the expected one.
pub(super) fn server_info(frame: &Message, server: &str) -> Result<Option<Value>, Error> {
    let Message::Text(text) = frame else {
        return Err(disconnected(server));
    };
    let mut value: Value = serde_json::from_str(text).map_err(|_| disconnected(server))?;
    if value["type"] == "hello.rejected" {
        return Err(error(
            "authentication_failed",
            "Replace the host credentials",
        ));
    }
    let info = &value["message"]["payload"];
    if value["type"] != "session"
        || value["message"]["type"] != "status"
        || info["status"] != "server_info"
    {
        return Ok(None);
    }
    if info["serverId"] != server {
        return Err(error(
            "server_id_mismatch",
            "Host identity changed; explicit replacement required",
        ));
    }
    if info["features"]["connectedHosts"] != true {
        return Err(error(
            "unsupported_capability",
            "Update the destination daemon",
        ));
    }
    Ok(Some(value["message"]["payload"].take()))
}
