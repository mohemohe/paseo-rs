use super::session::{self, CHANNEL_TIMEOUT, Endpoint};
use super::*;
use crate::{services::DaemonServices, transport};
use futures_util::{sink, stream};
use serde_json::{Value, json};
use std::sync::OnceLock;
use tokio_tungstenite::tungstenite::Message;

impl HostSession {
    pub(crate) async fn open_link(
        &self,
        ctx: &SessionContext,
        services: Arc<DaemonServices>,
        p: HostsLinkOpenRequestPayload,
    ) {
        let open = || {
            if self.routed() {
                return Err(error(
                    "unsupported_capability",
                    "Connected hosts support one hop",
                ));
            }
            self.check_limit(false)?;
            self.begin(ctx, &p.request_id, p.channel_id, None)
        };
        let endpoint = match open() {
            Ok(endpoint) => endpoint,
            Err(e) => return fail(ctx, p.request_id, "hosts.link.open.request", e).await,
        };
        let route_id = endpoint.id.clone();
        spawn_socket(endpoint, services);
        ctx.send_session(SessionOutboundMessage::HostsLinkOpenResponse {
            payload: Box::new(HostsLinkOpenResponsePayload {
                request_id: p.request_id,
                route_id,
                flow_control: p.flow_control.filter(|on| *on),
            }),
        })
        .await;
    }
}

fn transform_hello(frame: Message, parent: &str) -> Result<Message, Error> {
    let Message::Text(text) = frame else {
        return Err(error("permission_denied", "Expected hello"));
    };
    let invalid = || error("permission_denied", "Invalid hello");
    let mut hello: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if hello["type"] == "tunnel_hello" && hello["ticket"].as_str().is_some_and(|t| !t.is_empty()) {
        return Ok(Message::Text(text));
    }
    if hello["type"] != "hello" {
        return Err(invalid());
    }
    let client = hello["clientId"].as_str().ok_or_else(invalid)?;
    hello["clientId"] = json!(session::identity("link", &[parent, client]));
    hello["routed"] = json!(true);
    // The parent authenticated already.
    for proof in ["auth", "device", "invite"] {
        hello.as_object_mut().unwrap().remove(proof);
    }
    Ok(Message::text(hello.to_string()))
}

fn closed(code: u16, reason: &str) -> Error {
    error(
        match code {
            1009 => "resource_limit",
            1008 => "permission_denied",
            _ => "host_offline",
        },
        reason,
    )
}

// Use the ordinary post-upgrade connection loop, with in-memory message endpoints.
// No TCP listener, second authentication, or independent authority is involved.
fn spawn_socket(endpoint: Endpoint, services: Arc<DaemonServices>) {
    let Endpoint { ctx, id, input } = endpoint;
    let signals = ctx.hosts.signals();
    let (client, ceiling) = ctx.host_identity();
    let mut info = services.server_info().clone();
    let parent = json!([ctx.principal().account_id, client]).to_string();
    info.permissions = Some(ceiling);
    let failure = Arc::new(OnceLock::new());
    let read_failure = failure.clone();
    let reader = stream::unfold(
        (input, ctx.disconnect_watch(), Some(parent)),
        move |(mut input, mut disconnect, parent)| {
            let failure = read_failure.clone();
            async move {
                let frame = tokio::select! {
                    _ = disconnect.wait_for(|v| *v) => return None,
                    frame = input.recv() => frame?,
                };
                if input.is_closed() {
                    return None;
                }
                let frame = if let Some(parent) = parent {
                    match transform_hello(frame, &parent) {
                        Ok(frame) => frame,
                        Err(e) => {
                            let _ = failure.set(e);
                            return None;
                        }
                    }
                } else {
                    frame
                };
                Some((Ok(frame), (input, disconnect, None)))
            }
        },
    );

    let writer = sink::unfold(
        (ctx.clone(), id.clone(), failure.clone(), 0u64),
        |(ctx, id, failure, sequence), frame| async move {
            let result = match frame {
                Message::Close(Some(frame)) => Err(closed(frame.code.into(), &frame.reason)),
                Message::Close(None) => Err(closed(1000, "Host channel closed")),
                frame => session::output(&ctx, &id, frame, true).await,
            };
            result.map_err(|e| {
                let _ = failure.set(e);
            })?;
            // Text and binary share a single implicit sequence, starting at one.
            Ok::<_, ()>((ctx, id, failure, sequence + 1))
        },
    );
    tokio::spawn(async move {
        transport::run_session(
            Box::pin(reader),
            Box::pin(writer),
            Arc::new(info),
            services,
            signals,
            CHANNEL_TIMEOUT,
            transport::SessionAdmission::inherited(&ctx),
        )
        .await;
        let reason = failure
            .get()
            .cloned()
            .unwrap_or_else(|| closed(1000, "Host channel closed"));
        session::release(&ctx, &id, Some(reason)).await;
    });
}
