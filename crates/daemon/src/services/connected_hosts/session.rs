use super::*;
use crate::transport::DaemonSignals;
use sha2::{Digest, Sha256};
use std::sync::{Mutex as StdMutex, OnceLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message;

const MIB: usize = 1024 * 1024;
pub(super) const CHANNEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

struct Channel {
    id: String,
    scope: String,
    input: mpsc::Sender<Message>,
    // A permit is held from admission to subscription release on the managing daemon.
    route: Option<OwnedSemaphorePermit>,
}

#[derive(Default)]
pub(crate) struct HostSession {
    signals: OnceLock<DaemonSignals>,
    session_id: OnceLock<String>,
    source: OnceLock<String>,
    routed: OnceLock<bool>,
    // Insertion order determines which caller route a scope-only close releases.
    channels: StdMutex<Vec<Channel>>,
    client_output: OnceLock<Arc<Semaphore>>,
    link_output: OnceLock<Arc<Semaphore>>,
}

pub(super) struct Endpoint {
    pub ctx: SessionContext,
    pub id: String,
    pub input: mpsc::Receiver<Message>,
}

pub(super) fn identity(prefix: &str, fields: &[&str]) -> String {
    let bytes = serde_json::to_vec(fields).expect("identity fields serialize");
    format!("{prefix}-{:x}", Sha256::digest(bytes))
}

fn component(value: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").unwrap();
        }
    }
    encoded
}

impl HostSession {
    pub(crate) fn attach(&self, signals: DaemonSignals) {
        let _ = self.signals.set(signals);
    }

    pub(super) fn signals(&self) -> DaemonSignals {
        self.signals.get().expect("attached socket").clone()
    }

    pub(crate) fn hello(
        &self,
        info: &ServerInfoStatusPayload,
        routed: Option<bool>,
        producer: Option<HelloProducer>,
    ) -> Option<String> {
        let routed = routed == Some(true);
        let _ = self.routed.set(routed);
        let principal = info.source_id.as_deref()?;
        let source = match producer {
            Some(p) if routed => format!(
                "route:{}:{}:{}",
                component(principal),
                component(p.server_id.as_str()),
                component(p.source_id.as_str())
            ),
            _ => principal.to_owned(),
        };
        let _ = self.source.set(source.clone());
        Some(source)
    }

    pub(crate) fn source(&self) -> &str {
        self.source.get().map_or("", String::as_str)
    }

    pub(super) fn routed(&self) -> bool {
        self.routed.get() == Some(&true)
    }

    pub(crate) fn set_session_id(&self, id: String) {
        let _ = self.session_id.set(id);
    }

    pub(crate) fn session_id(&self) -> &str {
        self.known_session_id()
            .expect("client attached before dispatch")
    }

    pub(crate) fn known_session_id(&self) -> Option<&str> {
        self.session_id.get().map(String::as_str)
    }

    pub(super) fn check_limit(&self, route: bool) -> Result<(), Error> {
        let channels = self.channels.lock().unwrap();
        let count = channels
            .iter()
            .filter(|c| c.route.is_some() == route)
            .count();
        match route {
            true if count >= 32 => Err(error(
                "resource_limit",
                "Too many routed sessions for this caller",
            )),
            false if count >= 128 => Err(error("resource_limit", "Too many host channels")),
            _ => Ok(()),
        }
    }

    // Opens are dispatched in socket order. Dropping the sole sender ends the reader
    // on release, including when an open is still waiting for the destination.
    pub(super) fn begin(
        &self,
        ctx: &SessionContext,
        request: &str,
        scope: String,
        route: Option<OwnedSemaphorePermit>,
    ) -> Result<Endpoint, Error> {
        let ids = ctx
            .begin_subscription(request, None)
            .map_err(|e| error("invalid_message", e))?;
        let id = ids.id.clone();
        let (tx, input) = mpsc::channel(256);
        let family = if route.is_some() {
            "host-route"
        } else {
            "host-link"
        };
        let owner = Arc::downgrade(&ctx.hosts);
        let released = id.clone();
        let displaced = ctx.register_subscription_with_publish(
            family,
            ids,
            Box::new(move || {
                Box::pin(async move {
                    if let Some(owner) = owner.upgrade() {
                        owner.channels.lock().unwrap().retain(|c| c.id != released);
                    }
                })
            }),
            || {
                self.channels.lock().unwrap().push(Channel {
                    id: id.clone(),
                    scope,
                    input: tx,
                    route,
                });
            },
        );
        debug_assert!(displaced.is_empty());
        Ok(Endpoint {
            ctx: ctx.clone(),
            id,
            input,
        })
    }

    pub(crate) async fn binary(&self, ctx: &SessionContext, bytes: &[u8]) -> bool {
        let Some((id, data)) = decode_host_route_frame(bytes) else {
            ctx.outbound()
                .send_close(1008, "Invalid host routing frame")
                .await;
            return false;
        };
        self.frame(ctx, &id, Message::binary(data.to_vec())).await;
        true
    }

    pub(crate) async fn frame(&self, ctx: &SessionContext, id: &str, message: Message) {
        let full = self
            .channels
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.id == id)
            .is_some_and(|c| {
                matches!(
                    c.input.try_send(message),
                    Err(mpsc::error::TrySendError::Full(_))
                )
            });
        if full {
            release(
                ctx,
                id,
                Some(error("resource_limit", "Host input buffer limit reached")),
            )
            .await;
        }
    }

    pub(crate) async fn close(&self, ctx: &SessionContext, p: HostsRouteCloseRequestPayload) {
        let (ids, link) = {
            let channels = self.channels.lock().unwrap();
            let id = p.route_id.as_deref().filter(|s| !s.is_empty());
            let scope = p.scope_id.as_deref().filter(|s| !s.is_empty());
            let links: Vec<_> = channels
                .iter()
                .filter(|c| {
                    c.route.is_none()
                        && (Some(c.id.as_str()) == id || Some(c.scope.as_str()) == scope)
                })
                .map(|c| c.id.clone())
                .collect();
            if links.is_empty() {
                let route = channels.iter().find(|c| {
                    c.route.is_some()
                        && match id {
                            Some(id) => c.id == id,
                            None => Some(c.scope.as_str()) == scope,
                        }
                });
                (route.map(|c| c.id.clone()).into_iter().collect(), false)
            } else {
                (links, true)
            }
        };
        for id in ids {
            release(
                ctx,
                &id,
                link.then(|| error("host_offline", "Host channel closed")),
            )
            .await;
        }
    }

    /// The caller may do something else now, so it has to open its routes again.
    pub(crate) async fn fail_routes(&self, ctx: &SessionContext) {
        let routes: Vec<_> = {
            let channels = self.channels.lock().unwrap();
            let routes = channels.iter().filter(|channel| channel.route.is_some());
            routes.map(|channel| channel.id.clone()).collect()
        };
        for id in routes {
            let changed = "Caller authority changed. Reconnecting with current grants.";
            release(ctx, &id, Some(error("permission_denied", changed))).await;
        }
    }

    pub(crate) fn ack(&self, _ack: HostsLinkAckRequestPayload) {
        // The virtual writer currently drains on physical write completion only.
    }
}

pub(super) async fn release(ctx: &SessionContext, id: &str, failure: Option<Error>) {
    if let Some(e) = failure {
        ctx.subscription_outbound(id)
            .send_session(SessionOutboundMessage::HostsRouteClosed {
                payload: Box::new(HostsRouteClosedPayload {
                    subscription_id: id.to_owned(),
                    code: e.code,
                    message: e.message,
                }),
            })
            .await;
    }
    if let Some(cleanup) = ctx.take_subscription_release(id) {
        cleanup().await;
    }
}

// Both sides use the same outer event and binary header. Reserve the escaped
// wire length until the physical writer has actually completed this frame.
pub(super) async fn output(
    ctx: &SessionContext,
    id: &str,
    frame: Message,
    link: bool,
) -> Result<(), Error> {
    let (budget, reason) = if link {
        (
            ctx.hosts
                .link_output
                .get_or_init(|| Arc::new(Semaphore::new(64 * MIB - 65536))),
            "Host channel output limit reached",
        )
    } else {
        (
            ctx.hosts
                .client_output
                .get_or_init(|| Arc::new(Semaphore::new(32 * MIB))),
            "The receiving client cannot keep up with host output",
        )
    };
    let limit = || error("resource_limit", reason);
    let wire = match frame {
        Message::Text(data) => {
            let event = WSOutboundMessage::Session {
                message: SessionOutboundMessage::HostsRouteFrame {
                    payload: Box::new(HostsRouteFramePayload {
                        subscription_id: id.to_owned(),
                        data: data.to_string(),
                        binary: false,
                    }),
                },
            };
            Message::text(encode_ws_outbound(&event).map_err(|_| unexpected())?)
        }
        Message::Binary(bytes) => {
            Message::binary(encode_host_route_frame(id, &bytes).ok_or_else(limit)?)
        }
        _ => return Err(unexpected()),
    };
    let _permit = budget
        .try_acquire_many(wire.len() as u32)
        .map_err(|_| limit())?;
    if !ctx.subscription_outbound(id).send_host(wire).await {
        return Err(limit());
    }
    Ok(())
}
