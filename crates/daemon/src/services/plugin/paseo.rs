//! Server-plugin Paseo API calls routed through the daemon's existing session
//! handlers. Each call runs against a private synthetic session so the plugin
//! receives the same wire-shaped result as a regular modern client.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use crate::services::usage::USAGE_OFF_MESSAGE;
use futures_util::future::BoxFuture;
use paseo_protocol::{
    ClientType, DaemonPermission, HelloCapabilities, HostsRouteCloseRequestPayload,
    HostsRouteOpenRequestPayload, NonEmptyString, PluginId, SessionInboundMessage,
    UsageEntryReport, UsageListReportsResponsePayload, UsageListReportsUpdatePayload, UsageProblem,
    UsageReportEntry, WS_PROTOCOL_VERSION, WSInboundMessage, encode_ws_inbound,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::router::{
    DeliveryCapabilities, OutboundFrame, OutboundSender, SessionContext, outbound_channel,
};
use crate::services::DaemonServices;

pub(super) type ServicesCell = Arc<OnceLock<Weak<DaemonServices>>>;

/// The id of the daemon that the plugin runs on.
pub(super) fn server_id(services: &ServicesCell) -> Option<String> {
    let services = services.get().and_then(Weak::upgrade)?;
    Some(services.server_info().server_id.to_string())
}

static NEXT_SUBSCRIPTION_CONNECTION_ID: AtomicU64 = AtomicU64::new(1 << 63);

fn next_subscription_connection_id() -> u64 {
    NEXT_SUBSCRIPTION_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)
}

const HOST_CLIENT_CLOSED: &str = "Paseo host client is closed";
const HOST_ONE_HOP_MESSAGE: &str =
    "Connected hosts support one hop. Connect to the managing daemon to select a host.";
const HOST_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const SUBSCRIPTION_RESTORED_EVENT: &str = "$paseo.subscription.restored";

#[derive(Clone, Debug)]
pub(super) enum PaseoDelivery {
    Subscribed {
        subscription_id: u64,
        result: Result<Value, String>,
    },
    Event {
        subscription_id: u64,
        event: Value,
    },
    Closed {
        subscription_id: u64,
        error: Option<String>,
    },
}

pub(super) type PaseoDeliver = Arc<dyn Fn(PaseoDelivery) -> bool + Send + Sync>;

enum ActiveSubscription {
    Local {
        disconnect: watch::Sender<bool>,
        abort: tokio::task::AbortHandle,
    },
    Remote {
        scope: Weak<HostScope>,
        subscription_id: u64,
    },
}

impl Drop for ActiveSubscription {
    fn drop(&mut self) {
        match self {
            Self::Local { disconnect, abort } => {
                let _ = disconnect.send_replace(true);
                abort.abort();
            }
            Self::Remote {
                scope,
                subscription_id,
            } => {
                if let Some(scope) = scope.upgrade() {
                    scope.release_subscription(*subscription_id);
                }
            }
        }
    }
}

/// Per-worker bridge for the long-lived Paseo API subscriptions owned by one
/// plugin process. Dropping it disconnects every session and stops their
/// forwarders.
pub(super) struct PaseoHost {
    services: ServicesCell,
    plugin_id: String,
    deliver: PaseoDeliver,
    handle: tokio::runtime::Handle,
    active: Mutex<HashMap<u64, ActiveSubscription>>,
    hosts: Mutex<HashMap<String, Arc<HostScope>>>,
    /// For whom the plugin works. `None` is the plugin itself.
    session: Option<SessionContext>,
    sends: Sends,
}

/// Messages without an answer, such as the input of a terminal. They go one after the other, and
/// what the plugin asks later waits for them.
#[derive(Default)]
struct Sends {
    accepted: AtomicU64,
    done: watch::Sender<u64>,
}

impl Sends {
    /// Takes the place of a call, in the order of the calls.
    fn place(&self, send: bool) -> Place {
        let before = self.accepted.fetch_add(u64::from(send), Ordering::Relaxed);
        Place {
            before,
            done: send.then(|| self.done.clone()),
            turn: self.done.subscribe(),
        }
    }
}

struct Place {
    before: u64,
    turn: watch::Receiver<u64>,
    done: Option<watch::Sender<u64>>,
}

impl Place {
    async fn wait(&mut self) {
        let _ = self.turn.wait_for(|done| *done >= self.before).await;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(done) = &self.done {
            done.send_modify(|done| *done = (*done).max(self.before + 1));
        }
    }
}

impl PaseoHost {
    pub(super) fn new(services: ServicesCell, plugin_id: String, deliver: PaseoDeliver) -> Self {
        Self {
            services,
            plugin_id,
            deliver,
            handle: tokio::runtime::Handle::current(),
            active: Mutex::new(HashMap::new()),
            hosts: Mutex::new(HashMap::new()),
            session: None,
            sends: Sends::default(),
        }
    }

    /// The API of one call: it may do what the session that calls may (upstream
    /// `attachPluginScopedSocket`). Dropping it ends what the call opened.
    pub(super) fn for_caller(&self, session: SessionContext) -> Self {
        let mut host = Self::new(
            Arc::clone(&self.services),
            self.plugin_id.clone(),
            Arc::clone(&self.deliver),
        );
        host.session = Some(session);
        host
    }

    pub(super) fn release(&self, subscription_id: u64) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&subscription_id);
        drop(active);
    }

    pub(super) fn subscribe(
        self: &Arc<Self>,
        subscription_id: u64,
        method: String,
        payload: Value,
    ) {
        let (payload, host_id) = match extract_paseo_host(payload) {
            Ok(parts) => parts,
            Err(error) => {
                (self.deliver)(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err(error),
                });
                return;
            }
        };
        if let Some(host_id) = host_id {
            let scope = match self.host_scope(&host_id) {
                Ok(scope) => scope,
                Err(error) => {
                    (self.deliver)(PaseoDelivery::Subscribed {
                        subscription_id,
                        result: Err(error),
                    });
                    return;
                }
            };
            let request = match build_subscription(&method, payload) {
                Ok(request) => request,
                Err(error) => {
                    (self.deliver)(PaseoDelivery::Subscribed {
                        subscription_id,
                        result: Err(error),
                    });
                    return;
                }
            };
            match scope.start_subscription(subscription_id, &request, Arc::clone(&self.deliver)) {
                Ok(()) => {
                    self.active
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(
                            subscription_id,
                            ActiveSubscription::Remote {
                                scope: Arc::downgrade(&scope),
                                subscription_id,
                            },
                        );
                }
                Err(error) => {
                    (self.deliver)(PaseoDelivery::Subscribed {
                        subscription_id,
                        result: Err(error),
                    });
                }
            }
            return;
        }
        let services = match self.services.get().and_then(Weak::upgrade) {
            Some(services) => services,
            None => {
                (self.deliver)(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err("Plugin has no daemon connection".to_owned()),
                });
                return;
            }
        };
        let request = match build_subscription(&method, payload) {
            Ok(request) => request,
            Err(error) => {
                (self.deliver)(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err(error),
                });
                return;
            }
        };
        let (disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, frames) = outbound_channel(256, disconnect_rx.clone());
        let ctx = plugin_session_context(
            next_subscription_connection_id(),
            &services,
            &self.plugin_id,
            self.session.as_ref(),
            disconnect_rx,
            outbound,
        );
        let deliver = Arc::clone(&self.deliver);
        let task = self.handle.spawn(async move {
            // Hosts list observers keep only their outbound sender and a weak
            // handle to the subscription registry; the session context must
            // stay alive for the whole subscription.
            let _session = ctx.clone();
            let BuildSubscription {
                inbound,
                response_type,
                request_id,
                creation_key: _,
            } = request;
            let dispatch = crate::router::dispatch(Arc::clone(&services), ctx, inbound);
            serve_subscription(
                frames,
                response_type,
                request_id,
                subscription_id,
                deliver,
                dispatch,
            )
            .await;
        });
        let abort = task.abort_handle();
        drop(task);
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                subscription_id,
                ActiveSubscription::Local { disconnect, abort },
            );
    }

    fn host_scope(&self, host_id: &str) -> Result<Arc<HostScope>, String> {
        let scope = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(host_id)
            .cloned();
        match scope {
            Some(scope) if !scope.is_closed() => Ok(scope),
            _ => Err(HOST_CLIENT_CLOSED.to_owned()),
        }
    }

    fn close_host_client(&self, host_id: &str) {
        let scope = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(host_id);
        if let Some(scope) = scope {
            scope.close();
        }
    }
}

impl Drop for PaseoHost {
    fn drop(&mut self) {
        let hosts = std::mem::take(
            &mut *self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (_, scope) in hosts {
            scope.close();
        }
    }
}

fn extract_paseo_host(mut payload: Value) -> Result<(Value, Option<String>), String> {
    let Some(map) = payload.as_object_mut() else {
        return Ok((payload, None));
    };
    let Some(value) = map.remove("$paseoHost") else {
        return Ok((payload, None));
    };
    match value {
        Value::String(id) if !id.is_empty() => Ok((payload, Some(id))),
        Value::String(_) => Err("$paseoHost must be a non-empty string".to_owned()),
        _ => Err("$paseoHost must be a string".to_owned()),
    }
}

#[derive(Debug)]
struct HostOpenFailure {
    code: String,
    message: String,
}

impl HostOpenFailure {
    fn offline(message: impl Into<String>) -> Self {
        Self {
            code: "host_offline".to_owned(),
            message: message.into(),
        }
    }

    fn unsupported_capability(message: impl Into<String>) -> Self {
        Self {
            code: "unsupported_capability".to_owned(),
            message: message.into(),
        }
    }
}

fn open_failure_json(server_id: &str, failure: HostOpenFailure) -> String {
    json!({
        "message": failure.message,
        "code": failure.code,
        "serverId": server_id,
    })
    .to_string()
}

impl PaseoHost {
    async fn open_host_client(
        &self,
        services: ServicesCell,
        payload: &Value,
    ) -> Result<Value, String> {
        let server_id = payload
            .get("serverId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "hosts.client.open requires a string serverId".to_owned())?
            .to_owned();
        let result = match services.get().and_then(Weak::upgrade) {
            Some(services) => self.open_host_scope(&services, &server_id).await,
            None => Err(HostOpenFailure::offline("Plugin has no daemon connection")),
        };
        match result {
            Ok(host_id) => Ok(json!({ "hostId": host_id, "connectedHosts": true })),
            Err(failure) => Err(open_failure_json(&server_id, failure)),
        }
    }

    async fn open_remote_host_client(
        &self,
        host_id: &str,
        payload: &Value,
    ) -> Result<Value, String> {
        let server_id = payload
            .get("serverId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "hosts.client.open requires a string serverId".to_owned())?
            .to_owned();
        let scope = self.host_scope(host_id)?;
        let failure = scope.relay_hosts_route_open(&server_id).await?;
        Err(open_failure_json(&server_id, failure))
    }

    async fn open_host_scope(
        &self,
        services: &Arc<DaemonServices>,
        server_id: &str,
    ) -> Result<String, HostOpenFailure> {
        let scope_id = uuid::Uuid::new_v4().to_string();
        let session = self.session.as_ref();
        let opened =
            open_host_route(services, &self.plugin_id, session, server_id, &scope_id).await?;
        let host_id = uuid::Uuid::new_v4().to_string();
        let scope = Arc::new(HostScope {
            server_id: server_id.to_owned(),
            scope_id,
            services: Arc::downgrade(services),
            plugin_id: self.plugin_id.clone(),
            session: self.session.clone(),
            handle: self.handle.clone(),
            route: Mutex::new(None),
            state: Mutex::new(HostScopeState::default()),
            reconnect: Mutex::new(None),
        });
        scope.install_route(opened);
        self.hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(host_id.clone(), scope);
        Ok(host_id)
    }
}

struct OpenedRoute {
    route_id: String,
    features: Value,
    ctx: SessionContext,
    disconnect: watch::Sender<bool>,
    frames: mpsc::Receiver<OutboundFrame>,
    outbound: mpsc::UnboundedSender<String>,
    wire_rx: mpsc::UnboundedReceiver<String>,
}

async fn open_host_route(
    services: &Arc<DaemonServices>,
    plugin_id: &str,
    session: Option<&SessionContext>,
    server_id: &str,
    scope_id: &str,
) -> Result<OpenedRoute, HostOpenFailure> {
    let (disconnect, disconnect_rx) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(256, disconnect_rx.clone());
    let connection_id = next_subscription_connection_id();
    let ctx = plugin_session_context(
        connection_id,
        services,
        plugin_id,
        session,
        disconnect_rx,
        outbound,
    );
    ctx.hosts
        .set_session_id(format!("plugin-host-{plugin_id}-{scope_id}"));
    let request_id = uuid::Uuid::new_v4().to_string();
    let inbound = SessionInboundMessage::HostsRouteOpen(Box::new(HostsRouteOpenRequestPayload {
        request_id: request_id.clone(),
        server_id: server_id.to_owned(),
        scope_id: scope_id.to_owned(),
    }));
    let deadline = tokio::time::Instant::now() + HOST_HANDSHAKE_TIMEOUT;
    crate::router::dispatch(Arc::clone(services), ctx.clone(), inbound).await;
    let route_id = match wait_route_opened(&mut frames, &request_id, deadline).await {
        Ok(route_id) => route_id,
        Err(failure) => {
            close_open_attempt(&ctx, &disconnect, scope_id, None).await;
            return Err(failure);
        }
    };
    let hello = route_hello(scope_id, services.server_info().version.clone());
    let hello_text = match encode_ws_inbound(&hello) {
        Ok(text) => text,
        Err(error) => {
            close_open_attempt(&ctx, &disconnect, scope_id, Some(&route_id)).await;
            return Err(HostOpenFailure::offline(format!(
                "Host handshake failed: {error}"
            )));
        }
    };
    let verified = tokio::time::timeout_at(deadline, async {
        ctx.hosts
            .frame(&ctx, &route_id, WsMessage::text(hello_text))
            .await;
        wait_route_status(&mut frames, &route_id, server_id).await
    })
    .await;
    let verified = match verified {
        Ok(result) => result,
        Err(_) => Err(HostOpenFailure::offline("Host handshake timed out")),
    };
    let features = match verified {
        Ok(features) => features,
        Err(failure) => {
            close_open_attempt(&ctx, &disconnect, scope_id, Some(&route_id)).await;
            return Err(failure);
        }
    };
    let (wire_tx, wire_rx) = mpsc::unbounded_channel::<String>();
    Ok(OpenedRoute {
        route_id,
        features,
        ctx,
        disconnect,
        frames,
        outbound: wire_tx,
        wire_rx,
    })
}

async fn close_opened_route(opened: OpenedRoute) {
    opened
        .ctx
        .hosts
        .close(
            &opened.ctx,
            HostsRouteCloseRequestPayload {
                route_id: Some(opened.route_id),
                scope_id: None,
            },
        )
        .await;
    opened.disconnect.send_replace(true);
}

async fn close_open_attempt(
    ctx: &SessionContext,
    disconnect: &watch::Sender<bool>,
    scope_id: &str,
    route_id: Option<&str>,
) {
    ctx.hosts
        .close(
            ctx,
            HostsRouteCloseRequestPayload {
                route_id: route_id.map(str::to_owned),
                scope_id: if route_id.is_some() {
                    None
                } else {
                    Some(scope_id.to_owned())
                },
            },
        )
        .await;
    disconnect.send_replace(true);
}

async fn wait_route_opened(
    frames: &mut mpsc::Receiver<OutboundFrame>,
    request_id: &str,
    deadline: tokio::time::Instant,
) -> Result<String, HostOpenFailure> {
    let wait = async {
        loop {
            let Some(frame) = frames.recv().await else {
                return Err(HostOpenFailure::offline("Host connection closed"));
            };
            match frame {
                OutboundFrame::Host { written, .. } => {
                    let _ = written.send(());
                }
                OutboundFrame::Text(text) => {
                    let Some(message) = parse_session_message(&text) else {
                        continue;
                    };
                    let kind = message
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
                    let matches =
                        payload.get("requestId").and_then(Value::as_str) == Some(request_id);
                    if kind == "hosts.route.open.response" && matches {
                        let route_id = payload
                            .get("routeId")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| {
                                HostOpenFailure::offline("Invalid host route open response")
                            })?;
                        return Ok(route_id.to_owned());
                    }
                    if kind == "rpc_error" && matches {
                        let code = payload
                            .get("code")
                            .and_then(Value::as_str)
                            .filter(|code| !code.is_empty())
                            .unwrap_or("host_offline")
                            .to_owned();
                        let message = payload
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Could not admit host channel")
                            .to_owned();
                        return Err(HostOpenFailure { code, message });
                    }
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout_at(deadline, wait)
        .await
        .map_err(|_| HostOpenFailure::offline("Host handshake timed out"))?
}

fn parse_session_message(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text).ok()?;
    Some(value.get("message").cloned().unwrap_or(value))
}

fn route_frame_data(outer: &str, route_id: &str) -> Option<String> {
    let value: Value = serde_json::from_str(outer).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let message = value.get("message")?;
    if message.get("type").and_then(Value::as_str) != Some("hosts.route.frame") {
        return None;
    }
    let payload = message.get("payload")?;
    if payload.get("subscriptionId").and_then(Value::as_str) != Some(route_id) {
        return None;
    }
    if payload.get("binary").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    payload
        .get("data")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[derive(Debug)]
enum RouteStatus {
    Pending,
    /// With the features of the host.
    Verified(Value),
}

fn check_route_status(value: &Value, server_id: &str) -> Result<RouteStatus, HostOpenFailure> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "hello.rejected" {
        return Err(HostOpenFailure {
            code: "authentication_failed".to_owned(),
            message: "Replace the host credentials".to_owned(),
        });
    }
    if kind != "session" {
        return Ok(RouteStatus::Pending);
    }
    let Some(message) = value.get("message") else {
        return Ok(RouteStatus::Pending);
    };
    let message_kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if message_kind == "hello.rejected" {
        return Err(HostOpenFailure {
            code: "authentication_failed".to_owned(),
            message: "Replace the host credentials".to_owned(),
        });
    }
    if message_kind != "status" {
        return Ok(RouteStatus::Pending);
    }
    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
    if payload.get("status").and_then(Value::as_str) != Some("server_info") {
        return Ok(RouteStatus::Pending);
    }
    if payload.get("serverId").and_then(Value::as_str) != Some(server_id) {
        return Err(HostOpenFailure {
            code: "server_id_mismatch".to_owned(),
            message: "Host identity changed; explicit replacement required".to_owned(),
        });
    }
    if payload
        .get("features")
        .and_then(|features| features.get("connectedHosts"))
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(HostOpenFailure::unsupported_capability(
            "Update the destination daemon",
        ));
    }
    Ok(RouteStatus::Verified(payload["features"].clone()))
}

async fn wait_route_status(
    frames: &mut mpsc::Receiver<OutboundFrame>,
    route_id: &str,
    server_id: &str,
) -> Result<Value, HostOpenFailure> {
    loop {
        let Some(frame) = frames.recv().await else {
            return Err(HostOpenFailure::offline("Host connection closed"));
        };
        match frame {
            OutboundFrame::Host { message, written } => {
                let _ = written.send(());
                let WsMessage::Text(outer) = message else {
                    continue;
                };
                let Some(data) = route_frame_data(outer.as_str(), route_id) else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&data) else {
                    return Err(HostOpenFailure::offline("Invalid host handshake response"));
                };
                if let RouteStatus::Verified(features) = check_route_status(&value, server_id)? {
                    return Ok(features);
                }
            }
            OutboundFrame::Text(text) => {
                if let Some(message) = parse_session_message(&text) {
                    let kind = message
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
                    if kind == "hosts.route.closed"
                        && payload.get("subscriptionId").and_then(Value::as_str) == Some(route_id)
                    {
                        let code = payload
                            .get("code")
                            .and_then(Value::as_str)
                            .filter(|code| !code.is_empty())
                            .unwrap_or("host_offline")
                            .to_owned();
                        let message = payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("Host route closed")
                            .to_owned();
                        return Err(HostOpenFailure { code, message });
                    }
                }
            }
            _ => {}
        }
    }
}

fn route_hello(scope_id: &str, app_version: Option<String>) -> WSInboundMessage {
    let mut extra = std::collections::BTreeMap::new();
    for key in [
        "plugin_binary_payloads",
        "agent_active_turn_behaviors",
        "owned_subscriptions",
        "projected_subagent_timeline",
        "workspace_setup_blocked",
        "workspace_setup_observation",
        "workspace_waiting_status",
        paseo_protocol::WORKSPACE_ARCHIVE_WARNINGS_CAPABILITY,
        paseo_protocol::PROJECTLESS_WORKSPACES_CAPABILITY,
    ] {
        extra.insert(key.to_owned(), Value::Bool(true));
    }
    let capabilities = HelloCapabilities {
        voice: None,
        hello_rejection: Some(true),
        evolvable_hello_rejection: Some(true),
        push_notifications: None,
        explicit_event_subscriptions: Some(true),
        all_providers: Some(true),
        reasoning_merge_enum: Some(true),
        selective_agent_timeline: Some(true),
        custom_mode_icons: Some(true),
        terminal_reflowable_snapshot: Some(true),
        provider_subagents: Some(true),
        project_updates: Some(true),
        compact_provider_snapshots: Some(true),
        provider_snapshot_references: Some(true),
        timeline_replacement_invalidation: Some(true),
        timeline_rewind_operations: Some(true),
        timeline_notifications: Some(true),
        plugin_timeline_items: Some(true),
        timeline_provider_switches: Some(true),
        background_agents: Some(true),
        browser_host: None,
        binary_chunking_v1: None,
        frame_codecs: None,
        extra,
    };
    WSInboundMessage::Hello {
        session_permissions: None,
        routed: None,
        host_link: None,
        producer: None,
        client_id: NonEmptyString::new(format!("plugin-host-{scope_id}"))
            .expect("generated client id is non-empty"),
        client_type: ClientType::Cli,
        protocol_version: WS_PROTOCOL_VERSION,
        auth: None,
        device: None,
        invite: None,
        app_version,
        client_info: None,
        capabilities: Some(Box::new(capabilities)),
    }
}

const HOST_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const HOST_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(10);

struct ActiveRoute {
    route_id: String,
    /// What the host said that it offers.
    features: Value,
    ctx: SessionContext,
    disconnect: watch::Sender<bool>,
    outbound: mpsc::UnboundedSender<String>,
    reader: tokio::task::AbortHandle,
    sender_task: tokio::task::AbortHandle,
}

struct HostScope {
    server_id: String,
    scope_id: String,
    services: Weak<DaemonServices>,
    plugin_id: String,
    session: Option<SessionContext>,
    handle: tokio::runtime::Handle,
    route: Mutex<Option<ActiveRoute>>,
    state: Mutex<HostScopeState>,
    reconnect: Mutex<Option<tokio::task::AbortHandle>>,
}

#[derive(Default)]
struct HostScopeState {
    closed: bool,
    reconnecting: bool,
    pending: HashMap<String, Pending>,
    released_pending: HashSet<String>,
    subs: HashMap<u64, RemoteSubscription>,
    remote_subs: HashMap<String, u64>,
    creation_subs: HashMap<String, u64>,
}

enum Pending {
    Request {
        response_type: String,
        tx: mpsc::UnboundedSender<Value>,
    },
    Subscribe {
        response_type: String,
        subscription_id: u64,
    },
    Restore {
        response_type: String,
        subscription_id: u64,
    },
}

impl Pending {
    /// Whether a message of `kind` with the ID of the request is the answer. A request without a
    /// type takes any.
    fn answered_by(&self, kind: &str) -> bool {
        let expected = self.response_type();
        expected.is_empty() || expected == kind
    }

    fn response_type(&self) -> &str {
        match self {
            Self::Request { response_type, .. }
            | Self::Subscribe { response_type, .. }
            | Self::Restore { response_type, .. } => response_type,
        }
    }
}

struct RemoteSubscription {
    deliver: PaseoDeliver,
    remote_id: Option<String>,
    creation_key: Option<String>,
    inbound: SessionInboundMessage,
    response_type: &'static str,
    established: bool,
}

fn creation_key_for_event<'a>(kind: &str, payload: &'a Value) -> Option<&'a str> {
    match kind {
        "agent.create.update" | "workspace.create.update" => payload
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty()),
        _ => None,
    }
}

impl HostScope {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, HostScopeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_closed(&self) -> bool {
        self.lock_state().closed
    }

    fn is_reconnecting(&self) -> bool {
        self.lock_state().reconnecting
    }

    fn offline_error(&self) -> String {
        format!("Host {} is offline", self.server_id)
    }

    fn begin_request(
        &self,
        request_id: &str,
        response_type: &str,
    ) -> Result<mpsc::UnboundedReceiver<Value>, String> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = self.lock_state();
        if state.closed {
            return Err(HOST_CLIENT_CLOSED.to_owned());
        }
        if state.reconnecting {
            return Err(self.offline_error());
        }
        state.released_pending.remove(request_id);
        state.pending.insert(
            request_id.to_owned(),
            Pending::Request {
                response_type: response_type.to_owned(),
                tx,
            },
        );
        Ok(rx)
    }

    fn cancel_request(&self, request_id: &str) {
        self.lock_state().pending.remove(request_id);
    }

    fn send_wire(&self, text: String) -> Result<(), String> {
        let state = self.lock_state();
        if state.closed {
            return Err(HOST_CLIENT_CLOSED.to_owned());
        }
        if state.reconnecting {
            return Err(self.offline_error());
        }
        let outbound = {
            let route = self
                .route
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match route.as_ref() {
                Some(route) => route.outbound.clone(),
                None => return Err(self.offline_error()),
            }
        };
        drop(state);
        outbound.send(text).map_err(|_| self.offline_error())
    }

    /// Relays a `hosts.route.open` request to the remote daemon that this scope
    /// points at. Connected hosts support one hop, so a destination daemon is
    /// expected to reject the request with `unsupported_capability`; if it
    /// opens a route anyway, the route is closed immediately and reported as
    /// unsupported. Local scope errors (closed, reconnecting) are returned as
    /// plain `Err` strings to match the other Host backend errors.
    async fn relay_hosts_route_open(&self, server_id: &str) -> Result<HostOpenFailure, String> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let scope_id = uuid::Uuid::new_v4().to_string();
        let inbound =
            SessionInboundMessage::HostsRouteOpen(Box::new(HostsRouteOpenRequestPayload {
                request_id: request_id.clone(),
                server_id: server_id.to_owned(),
                scope_id,
            }));
        let wire = encode_ws_inbound(&WSInboundMessage::Session { message: inbound })
            .map_err(|error| format!("Host handshake failed: {error}"))?;
        let mut rx = self.begin_request(&request_id, "hosts.route.open.response")?;
        if let Err(error) = self.send_wire(wire) {
            self.cancel_request(&request_id);
            return Err(error);
        }
        let deadline = tokio::time::Instant::now() + HOST_HANDSHAKE_TIMEOUT;
        let response = match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(response)) => response,
            Ok(None) => {
                self.cancel_request(&request_id);
                return Ok(HostOpenFailure::offline("Host connection closed"));
            }
            Err(_) => {
                self.cancel_request(&request_id);
                return Ok(HostOpenFailure::offline("Host handshake timed out"));
            }
        };
        let kind = response
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = response.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error" {
            let code = payload
                .get("code")
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty())
                .unwrap_or("host_offline")
                .to_owned();
            let message = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Could not admit host channel")
                .to_owned();
            return Ok(HostOpenFailure { code, message });
        }
        if kind == "hosts.route.open.response" {
            if let Some(route_id) = payload
                .get("routeId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let close = SessionInboundMessage::HostsRouteClose(Box::new(
                    HostsRouteCloseRequestPayload {
                        route_id: Some(route_id.to_owned()),
                        scope_id: None,
                    },
                ));
                if let Ok(text) = encode_ws_inbound(&WSInboundMessage::Session { message: close }) {
                    let _ = self.send_wire(text);
                }
            }
            return Ok(HostOpenFailure::unsupported_capability(
                HOST_ONE_HOP_MESSAGE,
            ));
        }
        Ok(HostOpenFailure::offline("Invalid host route open response"))
    }

    fn start_subscription(
        &self,
        subscription_id: u64,
        request: &BuildSubscription,
        deliver: PaseoDeliver,
    ) -> Result<(), String> {
        let wire = encode_ws_inbound(&WSInboundMessage::Session {
            message: request.inbound.clone(),
        })
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
        {
            let mut state = self.lock_state();
            if state.closed {
                return Err(HOST_CLIENT_CLOSED.to_owned());
            }
            if state.reconnecting {
                return Err(self.offline_error());
            }
            let creation_key = request.creation_key.clone();
            state.subs.insert(
                subscription_id,
                RemoteSubscription {
                    deliver,
                    remote_id: None,
                    creation_key: creation_key.clone(),
                    inbound: request.inbound.clone(),
                    response_type: request.response_type,
                    established: false,
                },
            );
            if let Some(key) = creation_key {
                state.creation_subs.insert(key, subscription_id);
            }
            state.released_pending.remove(&request.request_id);
            state.pending.insert(
                request.request_id.clone(),
                Pending::Subscribe {
                    response_type: request.response_type.to_owned(),
                    subscription_id,
                },
            );
        }
        if let Err(error) = self.send_wire(wire) {
            self.release_subscription(subscription_id);
            return Err(error);
        }
        Ok(())
    }

    fn release_subscription(&self, subscription_id: u64) {
        let mut remote_release = None;
        {
            let mut state = self.lock_state();
            if let Some(sub) = state.subs.remove(&subscription_id) {
                if let Some(remote_id) = &sub.remote_id {
                    state.remote_subs.remove(remote_id);
                    remote_release = Some(remote_id.clone());
                }
                if let Some(key) = &sub.creation_key {
                    state.creation_subs.remove(key);
                }
            }
            let mut released = Vec::new();
            state.pending.retain(|request_id, pending| match pending {
                Pending::Subscribe {
                    subscription_id: id,
                    ..
                }
                | Pending::Restore {
                    subscription_id: id,
                    ..
                } if *id == subscription_id => {
                    released.push(request_id.clone());
                    false
                }
                _ => true,
            });
            for request_id in released {
                state.released_pending.insert(request_id);
            }
            if state.closed {
                remote_release = None;
            }
        }
        if let Some(remote_id) = remote_release {
            self.send_subscription_release(remote_id);
        }
    }

    fn send_subscription_release(&self, remote_id: String) {
        let inbound = SessionInboundMessage::SubscriptionRelease {
            request_id: uuid::Uuid::new_v4().to_string(),
            subscription_id: remote_id,
        };
        if let Ok(text) = encode_ws_inbound(&WSInboundMessage::Session { message: inbound }) {
            let _ = self.send_wire(text);
        }
    }

    fn mark_closed(&self) -> Vec<(PaseoDeliver, PaseoDelivery)> {
        let mut actions = Vec::new();
        let mut state = self.lock_state();
        if state.closed {
            return actions;
        }
        state.closed = true;
        let pending = std::mem::take(&mut state.pending);
        for (_, pending) in pending {
            match pending {
                Pending::Request { tx, .. } => drop(tx),
                Pending::Subscribe {
                    subscription_id, ..
                } => {
                    if let Some(sub) = state.subs.remove(&subscription_id) {
                        actions.push((
                            sub.deliver,
                            PaseoDelivery::Subscribed {
                                subscription_id,
                                result: Err(HOST_CLIENT_CLOSED.to_owned()),
                            },
                        ));
                        if let Some(remote_id) = sub.remote_id {
                            state.remote_subs.remove(&remote_id);
                        }
                        if let Some(key) = sub.creation_key {
                            state.creation_subs.remove(&key);
                        }
                    }
                }
                Pending::Restore {
                    subscription_id, ..
                } => {
                    if let Some(sub) = state.subs.remove(&subscription_id) {
                        actions.push((
                            sub.deliver,
                            PaseoDelivery::Closed {
                                subscription_id,
                                error: Some(HOST_CLIENT_CLOSED.to_owned()),
                            },
                        ));
                        if let Some(remote_id) = sub.remote_id {
                            state.remote_subs.remove(&remote_id);
                        }
                        if let Some(key) = sub.creation_key {
                            state.creation_subs.remove(&key);
                        }
                    }
                }
            }
        }
        for (subscription_id, sub) in state.subs.drain() {
            actions.push((
                sub.deliver,
                PaseoDelivery::Closed {
                    subscription_id,
                    error: Some(HOST_CLIENT_CLOSED.to_owned()),
                },
            ));
        }
        state.remote_subs.clear();
        state.creation_subs.clear();
        state.released_pending.clear();
        actions
    }

    fn close(&self) {
        let actions = self.mark_closed();
        if let Some(reconnect) = self
            .reconnect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            reconnect.abort();
        }
        let active = self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(active) = active {
            active.disconnect.send_replace(true);
            active.reader.abort();
            active.sender_task.abort();
            let ctx = active.ctx;
            let route_id = active.route_id;
            drop(self.handle.spawn(async move {
                ctx.hosts
                    .close(
                        &ctx,
                        HostsRouteCloseRequestPayload {
                            route_id: Some(route_id),
                            scope_id: None,
                        },
                    )
                    .await;
            }));
        }
        for (deliver, delivery) in actions {
            deliver(delivery);
        }
    }

    fn install_route(self: &Arc<Self>, opened: OpenedRoute) {
        let OpenedRoute {
            route_id,
            features,
            ctx,
            disconnect,
            frames,
            outbound,
            mut wire_rx,
        } = opened;
        let mut route_slot = self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sender_scope = Arc::clone(self);
        let sender_route_id = route_id.clone();
        let sender_ctx = ctx.clone();
        let sender = self.handle.spawn(async move {
            while let Some(text) = wire_rx.recv().await {
                if sender_scope.is_closed() || !sender_scope.is_current_route(&sender_route_id) {
                    break;
                }
                sender_ctx
                    .hosts
                    .frame(&sender_ctx, &sender_route_id, WsMessage::text(text))
                    .await;
            }
        });
        let reader_scope = Arc::clone(self);
        let reader_route_id = route_id.clone();
        let reader = self.handle.spawn(async move {
            run_host_scope(reader_scope, reader_route_id, frames).await;
        });
        *route_slot = Some(ActiveRoute {
            route_id,
            features,
            ctx,
            disconnect,
            outbound,
            reader: reader.abort_handle(),
            sender_task: sender.abort_handle(),
        });
        drop(route_slot);
        drop(reader);
        drop(sender);
    }

    fn features(&self) -> Result<Value, String> {
        if self.is_closed() {
            return Err(HOST_CLIENT_CLOSED.to_owned());
        }
        let route = self
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let route = route.as_ref().ok_or_else(|| self.offline_error())?;
        Ok(route.features.clone())
    }

    fn is_current_route(&self, route_id: &str) -> bool {
        self.route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|route| route.route_id == route_id)
    }

    fn handle_route_lost(self: &Arc<Self>, route_id: &str) {
        let offline = self.offline_error();
        let mut actions: Vec<(PaseoDeliver, PaseoDelivery)> = Vec::new();
        let active = {
            let mut state = self.lock_state();
            if state.closed || state.reconnecting {
                return;
            }
            let mut route_slot = self
                .route
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(active) = route_slot.take() else {
                return;
            };
            if active.route_id != route_id {
                *route_slot = Some(active);
                return;
            }
            state.reconnecting = true;
            let pending = std::mem::take(&mut state.pending);
            for (_, pending) in pending {
                match pending {
                    Pending::Request { tx, .. } => drop(tx),
                    Pending::Subscribe {
                        subscription_id, ..
                    } => {
                        if let Some(sub) = state.subs.remove(&subscription_id) {
                            if let Some(remote_id) = &sub.remote_id {
                                state.remote_subs.remove(remote_id);
                            }
                            if let Some(key) = &sub.creation_key {
                                state.creation_subs.remove(key);
                            }
                            actions.push((
                                sub.deliver,
                                PaseoDelivery::Closed {
                                    subscription_id,
                                    error: Some(offline.clone()),
                                },
                            ));
                        }
                    }
                    // A restore that loses its route is retried by the next
                    // reconnect; keep the established subscription in `subs`.
                    // Its `remote_id` and `remote_subs` entries are cleared
                    // below with the other surviving subscriptions.
                    Pending::Restore { .. } => {}
                }
            }
            let close_ids: Vec<u64> = state
                .subs
                .iter()
                .filter(|(_, sub)| sub.creation_key.is_some() || !sub.established)
                .map(|(id, _)| *id)
                .collect();
            for subscription_id in close_ids {
                if let Some(sub) = state.subs.remove(&subscription_id) {
                    if let Some(remote_id) = &sub.remote_id {
                        state.remote_subs.remove(remote_id);
                    }
                    if let Some(key) = &sub.creation_key {
                        state.creation_subs.remove(key);
                    }
                    actions.push((
                        sub.deliver,
                        PaseoDelivery::Closed {
                            subscription_id,
                            error: Some(offline.clone()),
                        },
                    ));
                }
            }
            state.remote_subs.clear();
            state.released_pending.clear();
            for sub in state.subs.values_mut() {
                sub.remote_id = None;
            }
            drop(route_slot);
            drop(state);
            active
        };
        active.disconnect.send_replace(true);
        active.sender_task.abort();
        let scope = Arc::clone(self);
        let task = self.handle.spawn(async move {
            reconnect_host_scope(scope).await;
        });
        *self
            .reconnect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task.abort_handle());
        drop(task);
        if self.is_closed()
            && let Some(reconnect) = self
                .reconnect
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        {
            reconnect.abort();
        }
        for (deliver, delivery) in actions {
            deliver(delivery);
        }
    }

    fn complete_reconnect(self: &Arc<Self>, opened: OpenedRoute) -> Result<(), Box<OpenedRoute>> {
        let mut actions: Vec<(PaseoDeliver, PaseoDelivery)> = Vec::new();
        let mut restore_wires = Vec::new();
        let outbound = opened.outbound.clone();
        {
            let mut state = self.lock_state();
            if state.closed {
                return Err(Box::new(opened));
            }
            state.reconnecting = false;
            self.install_route(opened);
            let restore_ids: Vec<u64> = state
                .subs
                .iter()
                .filter(|(_, sub)| sub.established && sub.creation_key.is_none())
                .map(|(id, _)| *id)
                .collect();
            for subscription_id in restore_ids {
                let Some((inbound, response_type)) = state
                    .subs
                    .get(&subscription_id)
                    .map(|sub| (sub.inbound.clone(), sub.response_type))
                else {
                    continue;
                };
                let request_id = uuid::Uuid::new_v4().to_string();
                let restored = resubscribe_inbound(&inbound, &request_id).and_then(|inbound| {
                    encode_ws_inbound(&WSInboundMessage::Session { message: inbound })
                        .map_err(|error| format!("Invalid Paseo API request: {error}"))
                });
                match restored {
                    Ok(wire) => {
                        state.pending.insert(
                            request_id,
                            Pending::Restore {
                                response_type: response_type.to_owned(),
                                subscription_id,
                            },
                        );
                        restore_wires.push(wire);
                    }
                    Err(error) => {
                        if let Some(sub) = state.subs.remove(&subscription_id) {
                            if let Some(remote_id) = &sub.remote_id {
                                state.remote_subs.remove(remote_id);
                            }
                            if let Some(key) = &sub.creation_key {
                                state.creation_subs.remove(key);
                            }
                            actions.push((
                                sub.deliver,
                                PaseoDelivery::Closed {
                                    subscription_id,
                                    error: Some(error),
                                },
                            ));
                        }
                    }
                }
            }
        }
        for wire in restore_wires {
            let _ = outbound.send(wire);
        }
        for (deliver, delivery) in actions {
            deliver(delivery);
        }
        Ok(())
    }

    fn handle_message(&self, message: Value) {
        let mut actions: Vec<(PaseoDeliver, PaseoDelivery)> = Vec::new();
        let mut releases = Vec::new();
        {
            let mut state = self.lock_state();
            if state.closed {
                return;
            }
            let kind = message
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let payload = message.get("payload").cloned().unwrap_or(Value::Null);
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if kind == "rpc_error" {
                if let Some(request_id) = request_id.as_deref() {
                    if let Some(pending) = state.pending.remove(request_id) {
                        match pending {
                            Pending::Request { tx, .. } => {
                                let _ = tx.send(message);
                            }
                            Pending::Subscribe {
                                subscription_id, ..
                            } => {
                                if let Some(sub) = state.subs.remove(&subscription_id) {
                                    if let Some(remote_id) = &sub.remote_id {
                                        state.remote_subs.remove(remote_id);
                                    }
                                    if let Some(key) = &sub.creation_key {
                                        state.creation_subs.remove(key);
                                    }
                                    let error = payload
                                        .get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Paseo API request failed")
                                        .to_owned();
                                    actions.push((
                                        sub.deliver,
                                        PaseoDelivery::Subscribed {
                                            subscription_id,
                                            result: Err(error),
                                        },
                                    ));
                                }
                            }
                            Pending::Restore {
                                subscription_id, ..
                            } => {
                                if let Some(sub) = state.subs.remove(&subscription_id) {
                                    if let Some(remote_id) = &sub.remote_id {
                                        state.remote_subs.remove(remote_id);
                                    }
                                    if let Some(key) = &sub.creation_key {
                                        state.creation_subs.remove(key);
                                    }
                                    let error = payload
                                        .get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Paseo API request failed")
                                        .to_owned();
                                    actions.push((
                                        sub.deliver,
                                        PaseoDelivery::Closed {
                                            subscription_id,
                                            error: Some(error),
                                        },
                                    ));
                                }
                            }
                        }
                    } else {
                        state.released_pending.remove(request_id);
                    }
                }
            } else {
                let resolved_id = match request_id {
                    Some(id) => Some(id),
                    None if !kind.is_empty() => {
                        let mut matches = state
                            .pending
                            .iter()
                            .filter(|(_, pending)| pending.response_type() == kind)
                            .map(|(id, _)| id.clone());
                        let first = matches.next();
                        if first.is_some() && matches.next().is_none() {
                            first
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                let mut handled = false;
                if let Some(request_id) = resolved_id {
                    let pending_kind = state.pending.get(&request_id).map(|pending| {
                        (
                            pending.answered_by(&kind),
                            matches!(pending, Pending::Request { .. }),
                        )
                    });
                    if let Some((terminal, is_request)) = pending_kind {
                        if terminal {
                            let pending = state.pending.remove(&request_id);
                            match pending {
                                Some(Pending::Request { tx, .. }) => {
                                    let _ = tx.send(message.clone());
                                }
                                Some(Pending::Subscribe {
                                    subscription_id, ..
                                }) => {
                                    let remote_id = payload
                                        .get("subscriptionId")
                                        .and_then(Value::as_str)
                                        .filter(|id| !id.is_empty())
                                        .map(str::to_owned);
                                    let deliver = state.subs.get_mut(&subscription_id).map(|sub| {
                                        if let Some(remote_id) = &remote_id {
                                            sub.remote_id = Some(remote_id.clone());
                                        }
                                        sub.established = true;
                                        sub.deliver.clone()
                                    });
                                    if let Some(deliver) = deliver {
                                        if let Some(remote_id) = remote_id {
                                            state.remote_subs.insert(remote_id, subscription_id);
                                        }
                                        actions.push((
                                            deliver,
                                            PaseoDelivery::Subscribed {
                                                subscription_id,
                                                result: Ok(payload.clone()),
                                            },
                                        ));
                                    }
                                }
                                Some(Pending::Restore {
                                    subscription_id, ..
                                }) => {
                                    let remote_id = payload
                                        .get("subscriptionId")
                                        .and_then(Value::as_str)
                                        .filter(|id| !id.is_empty())
                                        .map(str::to_owned);
                                    let restore_error = if remote_id.is_none() {
                                        Some("The host omitted its subscription ID".to_owned())
                                    } else {
                                        restored_snapshot_error(&payload)
                                    };
                                    if let Some(error) = restore_error {
                                        if let Some(sub) = state.subs.remove(&subscription_id) {
                                            if let Some(remote_id) = &sub.remote_id {
                                                state.remote_subs.remove(remote_id);
                                            }
                                            if let Some(key) = &sub.creation_key {
                                                state.creation_subs.remove(key);
                                            }
                                            actions.push((
                                                sub.deliver,
                                                PaseoDelivery::Closed {
                                                    subscription_id,
                                                    error: Some(error),
                                                },
                                            ));
                                        }
                                    } else if let Some(remote_id) = remote_id {
                                        let deliver =
                                            state.subs.get_mut(&subscription_id).map(|sub| {
                                                sub.remote_id = Some(remote_id.clone());
                                                sub.established = true;
                                                sub.deliver.clone()
                                            });
                                        if let Some(deliver) = deliver {
                                            state.remote_subs.insert(remote_id, subscription_id);
                                            actions.push((
                                                deliver,
                                                PaseoDelivery::Event {
                                                    subscription_id,
                                                    event: json!({
                                                        "type": SUBSCRIPTION_RESTORED_EVENT,
                                                        "payload": payload.clone(),
                                                    }),
                                                },
                                            ));
                                        }
                                    }
                                }
                                None => {}
                            }
                            handled = true;
                        } else if is_request {
                            if let Some(Pending::Request { tx, .. }) =
                                state.pending.get(&request_id)
                            {
                                let _ = tx.send(message.clone());
                            }
                            handled = true;
                        }
                    } else if state.released_pending.remove(&request_id) {
                        if let Some(remote_id) = payload
                            .get("subscriptionId")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                        {
                            releases.push(remote_id.to_owned());
                        }
                        handled = true;
                    }
                }
                if !handled {
                    let by_subscription = payload
                        .get("subscriptionId")
                        .and_then(Value::as_str)
                        .and_then(|remote_id| state.remote_subs.get(remote_id).copied());
                    let subscription_id = by_subscription.or_else(|| {
                        creation_key_for_event(&kind, &payload)
                            .and_then(|key| state.creation_subs.get(key).copied())
                    });
                    if let Some(subscription_id) = subscription_id
                        && let Some(sub) = state.subs.get(&subscription_id)
                    {
                        actions.push((
                            sub.deliver.clone(),
                            PaseoDelivery::Event {
                                subscription_id,
                                event: message,
                            },
                        ));
                    }
                }
            }
        }
        for (deliver, delivery) in actions {
            deliver(delivery);
        }
        for remote_id in releases {
            self.send_subscription_release(remote_id);
        }
    }
}

async fn run_host_scope(
    scope: Arc<HostScope>,
    route_id: String,
    mut frames: mpsc::Receiver<OutboundFrame>,
) {
    loop {
        let Some(frame) = frames.recv().await else {
            break;
        };
        match frame {
            OutboundFrame::Host { message, written } => {
                let _ = written.send(());
                if let WsMessage::Text(outer) = message
                    && let Some(data) = route_frame_data(outer.as_str(), &route_id)
                    && let Ok(value) = serde_json::from_str::<Value>(&data)
                {
                    let message = value.get("message").cloned().unwrap_or(value);
                    scope.handle_message(message);
                }
            }
            OutboundFrame::Text(text) => {
                if let Some(message) = parse_session_message(&text) {
                    let kind = message
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
                    if kind == "hosts.route.closed"
                        && payload.get("subscriptionId").and_then(Value::as_str)
                            == Some(route_id.as_str())
                    {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    scope.handle_route_lost(&route_id);
}

async fn reconnect_host_scope(scope: Arc<HostScope>) {
    let mut delay = HOST_RECONNECT_INITIAL_BACKOFF;
    loop {
        tokio::time::sleep(delay).await;
        if scope.is_closed() {
            return;
        }
        let Some(services) = scope.services.upgrade() else {
            return;
        };
        match open_host_route(
            &services,
            &scope.plugin_id,
            scope.session.as_ref(),
            &scope.server_id,
            &scope.scope_id,
        )
        .await
        {
            Ok(opened) => match scope.complete_reconnect(opened) {
                Ok(()) => return,
                Err(opened) => {
                    close_opened_route(*opened).await;
                    return;
                }
            },
            Err(_failure) => {
                delay = (delay * 2).min(HOST_RECONNECT_MAX_BACKOFF);
            }
        }
    }
}

fn resubscribe_inbound(
    inbound: &SessionInboundMessage,
    request_id: &str,
) -> Result<SessionInboundMessage, String> {
    let mut value = serde_json::to_value(inbound)
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    let Some(object) = value.as_object_mut() else {
        return Err("Invalid Paseo API request".to_owned());
    };
    object.insert("requestId".to_owned(), json!(request_id));
    serde_json::from_value(value).map_err(|error| format!("Invalid Paseo API request: {error}"))
}

fn restored_snapshot_error(payload: &Value) -> Option<String> {
    let error = payload.get("error")?;
    let present = match error {
        Value::Null => false,
        Value::Bool(present) => *present,
        Value::String(text) => !text.is_empty(),
        _ => true,
    };
    if !present {
        return None;
    }
    Some(
        error
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or("Paseo API request failed")
            .to_owned(),
    )
}

struct BuildSubscription {
    inbound: SessionInboundMessage,
    response_type: &'static str,
    request_id: String,
    creation_key: Option<String>,
}

#[derive(Clone)]
enum Backend {
    Local {
        services: Arc<DaemonServices>,
        plugin_id: Arc<str>,
        session: Option<Box<SessionContext>>,
    },
    Host(Arc<HostScope>),
}

/// Answers a call of the plugin. The order of the calls is that of this function, not of the
/// futures it returns.
pub(super) fn call(
    host: Arc<PaseoHost>,
    services: ServicesCell,
    plugin_id: &str,
    method: String,
    payload: Value,
) -> BoxFuture<'static, Result<Value, String>> {
    let mut place = host.sends.place(method == "session.send");
    let plugin_id = plugin_id.to_owned();
    Box::pin(async move {
        place.wait().await;
        answer_call(host, services, &plugin_id, method, payload).await
    })
}

async fn answer_call(
    host: Arc<PaseoHost>,
    services: ServicesCell,
    plugin_id: &str,
    method: String,
    payload: Value,
) -> Result<Value, String> {
    match method.as_str() {
        "hosts.client.open" => {
            let (payload, host_id) = extract_paseo_host(payload)?;
            return match host_id {
                Some(host_id) => host.open_remote_host_client(&host_id, &payload).await,
                None => host.open_host_client(services, &payload).await,
            };
        }
        "hosts.client.close" => {
            let options = object(&payload)?;
            let host_id = options
                .get("hostId")
                .and_then(Value::as_str)
                .ok_or_else(|| "hosts.client.close requires a string hostId".to_owned())?
                .to_owned();
            host.close_host_client(&host_id);
            return Ok(json!({}));
        }
        _ => {}
    }
    let (payload, host_id) = extract_paseo_host(payload)?;
    let backend = match host_id {
        Some(host_id) => Backend::Host(host.host_scope(&host_id)?),
        None if host.session.is_none() && is_remote_agent_handle_method(method.as_str()) => {
            return Err(local_remote_agent_error(method.as_str()));
        }
        None => Backend::Local {
            services: services
                .get()
                .and_then(Weak::upgrade)
                .ok_or_else(|| "Plugin has no daemon connection".to_owned())?,
            plugin_id: Arc::from(plugin_id),
            session: host.session.clone().map(Box::new),
        },
    };
    match method.as_str() {
        "agents.list" => agents_list(&backend, payload).await,
        "agents.create" => agents_create(&backend, payload).await,
        "agents.timeline.append" => agents_timeline_append(&backend, payload).await,
        "agents.timeline.refetch" => agents_timeline_refetch(&backend, payload).await,
        "agents.send" => agents_send(&backend, payload).await,
        "agents.respondToPermission" => agents_respond_to_permission(&backend, payload).await,
        "workspaces.list" => workspaces_list(&backend, payload).await,
        "workspaces.create" => workspaces_create(&backend, payload).await,
        "workspaces.find" => workspaces_find(&backend, payload).await,
        "workspaces.open" => workspaces_open(&backend, payload).await,
        "workspaces.archive" => workspaces_archive(&backend, payload).await,
        "workspaces.setTitle" => workspace_title_set(&backend, payload).await,
        "workspaces.setMetadata" => workspace_metadata_update(&backend, payload).await,
        "workspaces.setPinned" => workspace_pin_set(&backend, payload).await,
        "workspaces.setLabel" => workspace_label_set(&backend, payload).await,
        "workspaces.listLabels" => workspace_label_list(&backend, payload).await,
        "workspaces.setBaseBranch" => workspace_base_branch_set(&backend, payload).await,
        "projects.list" => projects_list(&backend, payload).await,
        "session.request" => session_request(&backend, payload).await,
        "session.send" => session_send(&backend, payload).await,
        "session.info" => session_info(&backend),
        "providers.listModels" => {
            provider_message(
                &backend,
                payload,
                "list_provider_models_request",
                &["provider", "cwd"],
                "list_provider_models_response",
            )
            .await
        }
        "providers.listModes" => {
            provider_message(
                &backend,
                payload,
                "list_provider_modes_request",
                &["provider", "cwd"],
                "list_provider_modes_response",
            )
            .await
        }
        "providers.listControls" => {
            provider_draft_message(
                &backend,
                payload,
                "provider.controls.list.request",
                "provider.controls.list.response",
            )
            .await
        }
        "providers.listFeatures" => {
            provider_draft_message(
                &backend,
                payload,
                "list_provider_features_request",
                "list_provider_features_response",
            )
            .await
        }
        "providers.listAvailable" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            perform(
                &backend,
                json!({
                    "type": "list_available_providers_request",
                    "requestId": request_id,
                }),
                "list_available_providers_response",
            )
            .await
        }
        "providers.snapshot" => {
            provider_message(
                &backend,
                payload,
                "get_providers_snapshot_request",
                &["cwd", "ifNoneMatch"],
                "get_providers_snapshot_response",
            )
            .await
        }
        "providers.refresh" => {
            provider_message(
                &backend,
                payload,
                "refresh_providers_snapshot_request",
                &["cwd", "providers"],
                "refresh_providers_snapshot_response",
            )
            .await
        }
        "providers.diagnostic" => {
            provider_message(
                &backend,
                payload,
                "provider_diagnostic_request",
                &["provider"],
                "provider_diagnostic_response",
            )
            .await
        }
        "providers.listUsage" => providers_list_usage(&backend, payload).await,
        "config.get" => config_get(&backend, payload).await,
        "config.patch" => config_patch(&backend, payload).await,
        "hosts.list" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            perform(
                &backend,
                json!({"type": "hosts.list.request", "requestId": request_id}),
                "hosts.list.response",
            )
            .await
        }
        "hosts.add" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let input = options
                .remove("input")
                .filter(Value::is_object)
                .ok_or_else(|| "hosts.add requires an input object".to_owned())?;
            perform(
                &backend,
                json!({
                    "type": "hosts.add.request",
                    "requestId": request_id,
                    "input": input,
                }),
                "hosts.add.response",
            )
            .await
        }
        "hosts.update" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let registration_id = options
                .get("registrationId")
                .and_then(Value::as_str)
                .ok_or_else(|| "hosts.update requires a string registrationId".to_owned())?
                .to_owned();
            let patch = options
                .remove("patch")
                .filter(Value::is_object)
                .ok_or_else(|| "hosts.update requires a patch object".to_owned())?;
            perform(
                &backend,
                json!({
                    "type": "hosts.update.request",
                    "requestId": request_id,
                    "registrationId": registration_id,
                    "patch": patch,
                }),
                "hosts.update.response",
            )
            .await
        }
        "hosts.remove" => {
            let mut options = object(&payload)?;
            let request_id = take_request_id(&mut options)?;
            let registration_id = options
                .get("registrationId")
                .and_then(Value::as_str)
                .ok_or_else(|| "hosts.remove requires a string registrationId".to_owned())?
                .to_owned();
            perform(
                &backend,
                json!({
                    "type": "hosts.remove.request",
                    "requestId": request_id,
                    "registrationId": registration_id,
                }),
                "hosts.remove.response",
            )
            .await
        }
        other => Err(format!(
            "Paseo API method '{other}' is not supported by the paseo-rs plugin runtime"
        )),
    }
}

fn object(payload: &Value) -> Result<Map<String, Value>, String> {
    match payload {
        Value::Object(map) => Ok(map.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err("Paseo API options must be an object".to_owned()),
    }
}

fn take_request_id(options: &mut Map<String, Value>) -> Result<String, String> {
    match options.remove("requestId") {
        None | Some(Value::Null) => Ok(uuid::Uuid::new_v4().to_string()),
        Some(Value::String(id)) if !id.is_empty() => Ok(id),
        Some(Value::String(_)) => Ok(uuid::Uuid::new_v4().to_string()),
        Some(_) => Err("requestId must be a string".to_owned()),
    }
}

fn copy_fields(target: &mut Map<String, Value>, source: &Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = source.get(*field)
            && !value.is_null()
        {
            target.insert((*field).to_owned(), value.clone());
        }
    }
}

async fn agents_list(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    options.remove("timeout");
    options.remove("signal");
    if options
        .get("subscribe")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "agents.list subscriptions are not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("subscribe");
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("fetch_agents_request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "scope",
            "filter",
            "order",
            "sort",
            "page",
            "sync",
            "includeBackground",
        ],
    );
    perform(backend, Value::Object(message), "fetch_agents_response").await
}

fn agents_create_message(payload: &Value, subscribe: bool) -> Result<Map<String, Value>, String> {
    let mut options = object(payload)?;
    options.remove("onEvent");
    options.remove("workspaceId");
    let workspace_id = payload
        .get("workspaceId")
        .filter(|value| !value.is_null())
        .cloned();
    let request_id = take_request_id(&mut options)?;
    if !options.get("idempotencyKey").is_some_and(Value::is_string) {
        options.insert(
            "idempotencyKey".into(),
            json!(uuid::Uuid::new_v4().to_string()),
        );
    }
    let mut message = Map::new();
    message.insert("type".into(), json!("agent.create.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "idempotencyKey",
            "config",
            "env",
            "callerAgentId",
            "initialPrompt",
            "clientMessageId",
            "outputSchema",
            "images",
            "autoArchive",
            "internal",
            "background",
            "labels",
            "metadata",
            "worktreeName",
            "git",
            "worktree",
            "attachments",
            "agentId",
            "subscribe",
        ],
    );
    if subscribe {
        message.insert("subscribe".into(), json!(true));
    }
    if !message.get("config").is_some_and(Value::is_object) {
        return Err("agents.create requires a config object".into());
    }
    if let Some(workspace_id) = workspace_id {
        message.insert("workspaceId".into(), workspace_id);
    }
    Ok(message)
}

async fn agents_create(backend: &Backend, payload: Value) -> Result<Value, String> {
    let message = agents_create_message(&payload, false)?;
    perform(backend, Value::Object(message), "agent.create.response").await
}

fn is_remote_agent_handle_method(method: &str) -> bool {
    matches!(
        method,
        "agents.timeline.append"
            | "agents.timeline.refetch"
            | "agents.send"
            | "agents.respondToPermission"
    )
}

fn local_remote_agent_error(method: &str) -> String {
    format!("{method} is only available for remote host clients")
}

/// On its own daemon, only the API of a call sends these as requests.
fn require_remote_host(backend: &Backend, method: &str) -> Result<(), String> {
    match backend {
        Backend::Local { session: None, .. } => Err(local_remote_agent_error(method)),
        _ => Ok(()),
    }
}

async fn agents_timeline_append(backend: &Backend, payload: Value) -> Result<Value, String> {
    require_remote_host(backend, "agents.timeline.append")?;
    let mut options = object(&payload)?;
    let agent_id = options
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or_else(|| "agents.timeline.append requires a string agentId".to_owned())?
        .to_owned();
    let item = options
        .remove("item")
        .ok_or_else(|| "agents.timeline.append requires an item".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    let response = perform(
        backend,
        json!({
            "type": "agent.timeline.append.request",
            "requestId": request_id,
            "agentId": agent_id,
            "item": item,
        }),
        "agent.timeline.append.response",
    )
    .await?;
    let cursor: paseo_protocol::AgentTimelineCursor = serde_json::from_value(response)
        .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
    Ok(json!({"seq": cursor.seq, "epoch": cursor.epoch}))
}

async fn agents_timeline_refetch(backend: &Backend, payload: Value) -> Result<Value, String> {
    require_remote_host(backend, "agents.timeline.refetch")?;
    let mut options = object(&payload)?;
    let agent_id = options
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or_else(|| "agents.timeline.refetch requires a string agentId".to_owned())?
        .to_owned();
    let mut refetch = match options.remove("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err("Timeline refetch options must be an object".into()),
    };
    let request_id = take_request_id(&mut refetch)?;
    let timeout = match backend {
        Backend::Local { .. } => super::supervisor::refetch_timeout(&mut refetch)?,
        Backend::Host(_) => {
            refetch.remove("timeout");
            None
        }
    };
    refetch.remove("signal");
    let mut message = Map::new();
    message.insert("type".into(), json!("fetch_agent_timeline_request"));
    message.insert("requestId".into(), json!(request_id));
    message.insert("agentId".into(), json!(agent_id));
    copy_fields(
        &mut message,
        &refetch,
        &[
            "direction",
            "cursor",
            "limit",
            "projection",
            "mergeWindow",
            "wholeTurns",
        ],
    );
    let response = perform(
        backend,
        Value::Object(message),
        "fetch_agent_timeline_response",
    );
    let response = match timeout {
        Some((duration, milliseconds)) => {
            let started = tokio::time::Instant::now();
            match tokio::time::timeout(duration, response).await {
                Ok(response) if started.elapsed() < duration => response?,
                _ => {
                    return Err(format!(
                        "No response to fetch_agent_timeline_request after {milliseconds}ms"
                    ));
                }
            }
        }
        None => response.await?,
    };
    if let Some(error) = response
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        return Err(error.to_owned());
    }
    Ok(response)
}

async fn agents_send(backend: &Backend, payload: Value) -> Result<Value, String> {
    require_remote_host(backend, "agents.send")?;
    let mut options = object(&payload)?;
    let agent_id = options
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or_else(|| "agents.send requires a string agentId".to_owned())?
        .to_owned();
    let text = options
        .remove("text")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "agents.send requires a string text".to_owned())?;
    let mut send_options = match options.remove("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err("Send options must be an object".into()),
    };
    let message_id_missing = match send_options.get("messageId") {
        None | Some(Value::Null) => true,
        Some(Value::String(message_id)) => message_id.is_empty(),
        Some(_) => false,
    };
    if message_id_missing {
        send_options.insert("messageId".into(), json!(uuid::Uuid::new_v4().to_string()));
    }
    let mut message = Map::new();
    message.insert("type".into(), json!("send_agent_message_request"));
    message.insert("requestId".into(), json!(uuid::Uuid::new_v4().to_string()));
    message.insert("agentId".into(), json!(agent_id));
    message.insert("text".into(), json!(text));
    copy_fields(
        &mut message,
        &send_options,
        &[
            "sourceAgentId",
            "sourceAgentServerId",
            "sessionMode",
            "messageId",
            "activeTurnBehavior",
            "images",
            "attachments",
        ],
    );
    let response = perform(
        backend,
        Value::Object(message),
        "send_agent_message_response",
    )
    .await?;
    if response.get("accepted").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("sendAgentMessage rejected");
        return Err(error.to_owned());
    }
    Ok(json!({}))
}

async fn agents_respond_to_permission(backend: &Backend, payload: Value) -> Result<Value, String> {
    require_remote_host(backend, "agents.respondToPermission")?;
    let mut options = object(&payload)?;
    let agent_id = options
        .get("agentId")
        .and_then(Value::as_str)
        .ok_or_else(|| "agents.respondToPermission requires a string agentId".to_owned())?
        .to_owned();
    let request_id = options
        .remove("requestId")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "agents.respondToPermission requires a string requestId".to_owned())?;
    let response = options
        .remove("response")
        .ok_or_else(|| "agents.respondToPermission requires a response object".to_owned())?;
    let inbound: SessionInboundMessage = serde_json::from_value(json!({
        "type": "agent_permission_response",
        "agentId": agent_id,
        "requestId": request_id,
        "response": response,
    }))
    .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    match backend {
        Backend::Host(scope) => send_session_wire(scope, inbound)?,
        Backend::Local { services, .. } => {
            if !services.agent.has_live_agent(&agent_id).await {
                return Err(format!("Unknown agent '{agent_id}'"));
            }
            // The answer does not wait for what the agent does next.
            let backend = backend.clone();
            tokio::spawn(async move {
                let _ = start_request(&backend, inbound, &request_id, "").await;
            });
        }
    }
    Ok(json!({}))
}

fn send_session_wire(scope: &HostScope, inbound: SessionInboundMessage) -> Result<(), String> {
    let wire = encode_ws_inbound(&WSInboundMessage::Session { message: inbound })
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    scope.send_wire(wire)
}

async fn workspaces_open(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let cwd = options
        .remove("cwd")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "workspaces.open requires a string cwd".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({"type": "open_project_request", "requestId": request_id, "cwd": cwd}),
        "open_project_response",
    )
    .await
}

async fn workspaces_archive(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.archive requires a string workspaceId".to_owned())?
        .to_owned();
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("archive_workspace_request"));
    message.insert("requestId".into(), json!(request_id));
    message.insert("workspaceId".into(), json!(workspace_id));
    copy_fields(&mut message, &options, &["force"]);
    perform(
        backend,
        Value::Object(message),
        "archive_workspace_response",
    )
    .await
}

async fn workspace_title_set(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setTitle requires a string workspaceId".to_owned())?
        .to_owned();
    let title = options
        .remove("title")
        .ok_or_else(|| "workspaces.setTitle requires a title string or null".to_owned())?;
    if !(title.is_null() || title.is_string()) {
        return Err("workspaces.setTitle requires a title string or null".into());
    }
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({
            "type": "workspace.title.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "title": title,
        }),
        "workspace.title.set.response",
    )
    .await
}

async fn workspace_metadata_update(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setMetadata requires a string workspaceId".to_owned())?
        .to_owned();
    let patch = options
        .remove("patch")
        .filter(Value::is_object)
        .ok_or_else(|| "workspaces.setMetadata requires a patch object".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({
            "type": "workspace.metadata.update.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "patch": patch,
        }),
        "workspace.metadata.update.response",
    )
    .await
}

async fn workspace_pin_set(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setPinned requires a string workspaceId".to_owned())?
        .to_owned();
    let pinned = options
        .remove("pinned")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| "workspaces.setPinned requires a boolean pinned".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({
            "type": "workspace.pin.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "pinned": pinned,
        }),
        "workspace.pin.set.response",
    )
    .await
}

async fn workspace_label_list(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("workspace.label.list.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, &["sync"]);
    perform(
        backend,
        Value::Object(message),
        "workspace.label.list.response",
    )
    .await
}

async fn workspace_label_set(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setLabel requires a string workspaceId".to_owned())?
        .to_owned();
    let label = options
        .remove("label")
        .filter(Value::is_object)
        .ok_or_else(|| "workspaces.setLabel requires a label object".to_owned())?;
    let assigned = options
        .remove("assigned")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| "workspaces.setLabel requires a boolean assigned".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({
            "type": "workspace.label.assignment.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "label": label,
            "assigned": assigned,
        }),
        "workspace.label.assignment.set.response",
    )
    .await
}

async fn workspace_base_branch_set(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.setBaseBranch requires a string workspaceId".to_owned())?
        .to_owned();
    let base_ref = options
        .remove("baseRef")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| "workspaces.setBaseBranch requires a string baseRef".to_owned())?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({
            "type": "workspace.base_branch.set.request",
            "requestId": request_id,
            "workspaceId": workspace_id,
            "baseRef": base_ref,
        }),
        "workspace.base_branch.set.response",
    )
    .await
}

async fn providers_list_usage(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let inbound: SessionInboundMessage = serde_json::from_value(json!({
        "type": "usage.list_reports.request",
        "requestId": request_id,
    }))
    .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    let mut stream =
        start_request(backend, inbound, &request_id, "usage.list_reports.response").await?;
    let mut reports = Vec::new();
    let response = loop {
        let message = match stream.next().await {
            Some(Ok(message)) => message,
            Some(Err(error)) => return Err(error),
            None => return Err(stream.closed_error()),
        };
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id.as_str())
        {
            return Err(payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Paseo API request failed")
                .to_owned());
        }
        let matches_id = payload
            .get("requestId")
            .and_then(Value::as_str)
            .is_none_or(|id| id == request_id);
        if !matches_id {
            continue;
        }
        match kind {
            "usage.list_reports.update" => {
                let update: UsageListReportsUpdatePayload = serde_json::from_value(payload)
                    .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
                reports.push(*update.report);
            }
            "usage.list_reports.response" => {
                let response_payload: UsageListReportsResponsePayload =
                    serde_json::from_value(payload)
                        .map_err(|error| format!("Invalid Paseo API response: {error}"))?;
                break response_payload;
            }
            _ => {}
        }
    };
    if let Some(error) = response.error.as_option() {
        if error == USAGE_OFF_MESSAGE {
            return Err(error.clone());
        }
        return Err(format!("Failed to list provider usage: {error}"));
    }
    Ok(legacy_provider_usage(request_id, reports))
}

pub(crate) fn legacy_provider_usage(request_id: String, reports: Vec<UsageReportEntry>) -> Value {
    let now_ms = crate::router::unix_time_ms();
    let fetched_at = reports
        .iter()
        .map(|entry| entry.fetched_at.as_str())
        .min()
        .map(str::to_owned)
        .unwrap_or_else(crate::router::iso8601_utc_now);
    let providers = reports
        .into_iter()
        .filter_map(|entry| {
            let (status, report) = match &entry.report {
                UsageEntryReport::Available(report) => ("available", Some(report)),
                UsageEntryReport::Unavailable { .. } => ("unavailable", None),
                UsageEntryReport::Error(_) => ("error", None),
                UsageEntryReport::NotFetched => return None,
            };
            let display_name = match entry
                .account
                .label
                .as_deref()
                .filter(|label| !label.is_empty())
            {
                Some(label) => format!("{} ({label})", entry.source_label),
                None => entry.source_label.clone(),
            };
            let error = match &entry.report {
                UsageEntryReport::Error(error) => json!(error.error),
                UsageEntryReport::Unavailable { problem } => {
                    json!(legacy_usage_problem(problem, now_ms))
                }
                UsageEntryReport::Available(_) | UsageEntryReport::NotFetched => Value::Null,
            };
            let (plan_label, windows, balances, details) = match report {
                Some(report) => (
                    json!(report.plan_label),
                    json!(report.windows),
                    json!(report.balances.clone().unwrap_or_default()),
                    json!(report.details.clone().unwrap_or_default()),
                ),
                None => (Value::Null, json!([]), json!([]), json!([])),
            };
            Some(json!({
                "providerId": entry.source_id,
                "displayName": display_name,
                "status": status,
                "planLabel": plan_label,
                "windows": windows,
                "balances": balances,
                "details": details,
                "error": error,
            }))
        })
        .collect::<Vec<_>>();
    json!({
        "requestId": request_id,
        "fetchedAt": fetched_at,
        "providers": providers,
    })
}

fn legacy_usage_problem(problem: &UsageProblem, now_ms: i64) -> String {
    if let UsageProblem::NoQuota { detail } = problem {
        return detail.clone();
    }
    let refreshed_by = match problem {
        UsageProblem::Expired { refreshed_by, .. }
        | UsageProblem::Rejected { refreshed_by, .. } => refreshed_by.as_deref(),
        UsageProblem::NoQuota { .. } => None,
    };
    let remedy = match refreshed_by.filter(|tool| !tool.is_empty()) {
        Some(tool) => format!("Run {tool} to refresh it."),
        None => "Sign in again.".to_owned(),
    };
    match problem {
        UsageProblem::Rejected { status, .. } => {
            format!("Login rejected (HTTP {status}). {remedy}")
        }
        UsageProblem::Expired { expires_at, .. } => {
            let elapsed = crate::services::workspace::iso8601_to_unix_ms(expires_at.as_str())
                .map(|expires_at| now_ms.saturating_sub(expires_at).max(0))
                .unwrap_or(0);
            let ago = if elapsed >= 86_400_000 {
                format!("{}d ago", elapsed / 86_400_000)
            } else if elapsed >= 3_600_000 {
                format!("{}h ago", elapsed / 3_600_000)
            } else if elapsed >= 60_000 {
                format!("{}m ago", elapsed / 60_000)
            } else {
                "just now".to_owned()
            };
            format!("Login expired {ago}. {remedy}")
        }
        UsageProblem::NoQuota { .. } => unreachable!(),
    }
}

async fn workspaces_list(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    options.remove("timeout");
    options.remove("signal");
    if options
        .get("subscribe")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "workspaces.list subscriptions are not supported by the paseo-rs plugin runtime".into(),
        );
    }
    options.remove("subscribe");
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("fetch_workspaces_request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &["filter", "sort", "page", "sync", "includeBackground"],
    );
    perform(backend, Value::Object(message), "fetch_workspaces_response").await
}

fn workspaces_create_message(
    payload: &Value,
    subscribe: bool,
) -> Result<Map<String, Value>, String> {
    let mut options = object(payload)?;
    options.remove("onEvent");
    let request_id = take_request_id(&mut options)?;
    if !options.get("idempotencyKey").is_some_and(Value::is_string) {
        options.insert(
            "idempotencyKey".into(),
            json!(uuid::Uuid::new_v4().to_string()),
        );
    }
    let mut message = Map::new();
    message.insert("type".into(), json!("workspace.create.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(
        &mut message,
        &options,
        &[
            "workspaceId",
            "agent",
            "idempotencyKey",
            "title",
            "metadata",
            "firstAgentContext",
            "internal",
            "background",
            "callerAgentId",
            "source",
        ],
    );
    if subscribe {
        message.insert("subscribe".into(), json!(true));
    }
    if !message.contains_key("source") {
        return Err("workspaces.create requires a source".into());
    }
    Ok(message)
}

async fn workspaces_create(backend: &Backend, payload: Value) -> Result<Value, String> {
    let message = workspaces_create_message(&payload, false)?;
    perform(backend, Value::Object(message), "workspace.create.response").await
}

async fn workspaces_find(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let workspace_id = options
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "workspaces.find requires a string workspaceId".to_owned())?
        .to_owned();
    let mut request_id = take_request_id(&mut options)?;
    let mut cursor: Option<String> = None;
    loop {
        let mut page = Map::new();
        page.insert("limit".into(), json!(200));
        if let Some(cursor) = &cursor {
            page.insert("cursor".into(), json!(cursor));
        }
        let mut filter = Map::new();
        filter.insert("query".into(), json!(workspace_id));
        filter.insert("includeBackground".into(), json!(true));
        let mut message = Map::new();
        message.insert("type".into(), json!("fetch_workspaces_request"));
        message.insert("requestId".into(), json!(request_id));
        message.insert("filter".into(), Value::Object(filter));
        message.insert("page".into(), Value::Object(page));
        let result = perform(backend, Value::Object(message), "fetch_workspaces_response").await?;
        if let Some(entry) = result
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| {
                entries.iter().find(|entry| {
                    entry.get("id").and_then(Value::as_str) == Some(workspace_id.as_str())
                })
            })
        {
            return Ok(entry.clone());
        }
        let next = result
            .get("pageInfo")
            .and_then(|page| page.get("nextCursor"))
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_owned);
        match next {
            Some(next) => {
                cursor = Some(next);
                request_id = uuid::Uuid::new_v4().to_string();
            }
            None => return Ok(Value::Null),
        }
    }
}

async fn projects_list(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!("project.list.request"));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, &["sync"]);
    perform(backend, Value::Object(message), "project.list.response").await
}

async fn provider_message(
    backend: &Backend,
    payload: Value,
    kind: &str,
    fields: &[&str],
    response_type: &str,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let mut message = Map::new();
    message.insert("type".into(), json!(kind));
    message.insert("requestId".into(), json!(request_id));
    copy_fields(&mut message, &options, fields);
    perform(backend, Value::Object(message), response_type).await
}

async fn provider_draft_message(
    backend: &Backend,
    payload: Value,
    kind: &str,
    response_type: &str,
) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let draft_config = options
        .remove("draftConfig")
        .filter(Value::is_object)
        .ok_or_else(|| format!("{kind} requires a draftConfig object"))?;
    let message = json!({
        "type": kind,
        "requestId": request_id,
        "draftConfig": draft_config,
    });
    perform(backend, message, response_type).await
}

async fn config_get(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    perform(
        backend,
        json!({"type": "get_daemon_config_request", "requestId": request_id}),
        "get_daemon_config_response",
    )
    .await
}

async fn config_patch(backend: &Backend, payload: Value) -> Result<Value, String> {
    let mut options = object(&payload)?;
    let request_id = take_request_id(&mut options)?;
    let config = options
        .remove("config")
        .filter(Value::is_object)
        .ok_or_else(|| "config.patch requires a config object".to_owned())?;
    perform(
        backend,
        json!({
            "type": "set_daemon_config_request",
            "requestId": request_id,
            "config": config,
        }),
        "set_daemon_config_response",
    )
    .await
}

enum RequestStream {
    Local {
        frames: mpsc::Receiver<OutboundFrame>,
        _cancel: watch::Sender<bool>,
        _session: Box<SessionContext>,
    },
    Remote {
        scope: Arc<HostScope>,
        rx: mpsc::UnboundedReceiver<Value>,
    },
}

impl RequestStream {
    async fn next(&mut self) -> Option<Result<Value, String>> {
        match self {
            Self::Local { frames, .. } => loop {
                let frame = frames.recv().await?;
                let OutboundFrame::Text(text) = frame else {
                    continue;
                };
                match serde_json::from_str::<Value>(&text) {
                    Ok(value) => {
                        return Some(Ok(value.get("message").cloned().unwrap_or(value)));
                    }
                    Err(error) => {
                        return Some(Err(format!("Invalid Paseo API response: {error}")));
                    }
                }
            },
            Self::Remote { rx, .. } => rx.recv().await.map(Ok),
        }
    }

    fn closed_error(&self) -> String {
        match self {
            Self::Local { .. } => "No response from daemon for Paseo API request".to_owned(),
            Self::Remote { scope, .. } => {
                if scope.is_closed() {
                    HOST_CLIENT_CLOSED.to_owned()
                } else if scope.is_reconnecting() {
                    scope.offline_error()
                } else {
                    "No response from daemon for Paseo API request".to_owned()
                }
            }
        }
    }
}

async fn start_request(
    backend: &Backend,
    inbound: SessionInboundMessage,
    request_id: &str,
    response_type: &str,
) -> Result<RequestStream, String> {
    match backend {
        Backend::Local {
            services,
            plugin_id,
            session,
        } => {
            let (cancel, disconnect) = watch::channel(false);
            let (outbound, frames) = outbound_channel(256, disconnect.clone());
            let session = session.as_deref();
            let ctx = plugin_session_context(0, services, plugin_id, session, disconnect, outbound);
            crate::router::dispatch(Arc::clone(services), ctx.clone(), inbound).await;
            Ok(RequestStream::Local {
                frames,
                _cancel: cancel,
                _session: Box::new(ctx),
            })
        }
        Backend::Host(scope) => {
            let wire = encode_ws_inbound(&WSInboundMessage::Session { message: inbound })
                .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
            let rx = scope.begin_request(request_id, response_type)?;
            if let Err(error) = scope.send_wire(wire) {
                scope.cancel_request(request_id);
                return Err(error);
            }
            Ok(RequestStream::Remote {
                scope: Arc::clone(scope),
                rx,
            })
        }
    }
}

/// The message of the SDK, with its type and its request ID.
fn session_message(payload: Value) -> Result<(Map<String, Value>, String, String), String> {
    let mut message = object(&payload)?
        .remove("message")
        .and_then(|message| match message {
            Value::Object(message) => Some(message),
            _ => None,
        })
        .ok_or_else(|| "Paseo API message must be an object".to_owned())?;
    let kind = message.get("type").and_then(Value::as_str);
    let kind = kind.unwrap_or_default().to_owned();
    let request_id = take_request_id(&mut message)?;
    message.insert("requestId".into(), json!(request_id));
    Ok((message, kind, request_id))
}

/// `{payload}`, or the `{error}` that the host answered.
async fn session_request(backend: &Backend, payload: Value) -> Result<Value, String> {
    let (message, kind, request_id) = session_message(payload)?;
    Ok(match answer(backend, Value::Object(message), "").await? {
        Ok(payload) => json!({"payload": payload}),
        Err(error) => {
            let message = error["error"].as_str().unwrap_or(REQUEST_FAILED);
            let mut failure = json!({
                "message": message,
                "requestId": request_id,
                "requestType": error["requestType"].as_str().unwrap_or(&kind),
            });
            if let Some(code) = error["code"].as_str() {
                failure["code"] = json!(code);
            }
            json!({"error": failure})
        }
    })
}

/// Sends a message that has no answer.
async fn session_send(backend: &Backend, payload: Value) -> Result<Value, String> {
    let (mut message, ..) = session_message(payload)?;
    message.remove("requestId");
    let inbound: SessionInboundMessage = serde_json::from_value(Value::Object(message))
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    match backend {
        Backend::Host(scope) => send_session_wire(scope, inbound)?,
        Backend::Local { .. } => {
            start_request(backend, inbound, "", "").await?;
        }
    }
    Ok(json!({}))
}

fn session_info(backend: &Backend) -> Result<Value, String> {
    let features = match backend {
        Backend::Local { services, .. } => json!(services.server_info().features),
        Backend::Host(scope) => scope.features()?,
    };
    Ok(json!({"info": {"features": features}}))
}

const REQUEST_FAILED: &str = "Paseo API request failed";

async fn perform(backend: &Backend, message: Value, response_type: &str) -> Result<Value, String> {
    answer(backend, message, response_type)
        .await?
        .map_err(|error| error["error"].as_str().unwrap_or(REQUEST_FAILED).to_owned())
}

/// The payload of the answer, or of the error that came instead. An empty `response_type` takes
/// any message with the ID of the request.
async fn answer(
    backend: &Backend,
    message: Value,
    response_type: &str,
) -> Result<Result<Value, Value>, String> {
    let request_id = message
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Paseo API request is missing requestId".to_owned())?
        .to_owned();
    let inbound: SessionInboundMessage = serde_json::from_value(message)
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    let mut stream = start_request(backend, inbound, &request_id, response_type).await?;
    loop {
        let message = match stream.next().await {
            Some(Ok(message)) => message,
            Some(Err(error)) => return Err(error),
            None => return Err(stream.closed_error()),
        };
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id.as_str())
        {
            return Ok(Err(payload));
        }
        let answered = payload.get("requestId").and_then(Value::as_str);
        let answers = match answered {
            Some(id) => id == request_id && (response_type.is_empty() || kind == response_type),
            None => kind == response_type,
        };
        if answers {
            return Ok(Ok(payload));
        }
    }
}

/// What the SDK observes itself: the requests and their answers.
const OBSERVED: [(&str, &str); 6] = [
    (
        "session.events.set_subscription.request",
        "session.events.set_subscription.response",
    ),
    (
        "agent.timeline.set_subscription.request",
        "agent.timeline.set_subscription.response",
    ),
    ("agent.queue.sync.request", "agent.queue.sync.response"),
    (
        "access.accounts.list.request",
        "access.accounts.list.response",
    ),
    (
        "authentication.list_sources.request",
        "authentication.list_sources.response",
    ),
    (
        "authentication.observe_attempt.request",
        "authentication.observe_attempt.response",
    ),
];

fn plugin_session_context(
    connection_id: u64,
    services: &Arc<DaemonServices>,
    plugin_id: &str,
    session: Option<&SessionContext>,
    disconnect: watch::Receiver<bool>,
    outbound: OutboundSender,
) -> SessionContext {
    let mut ctx = SessionContext::new(connection_id, outbound, disconnect);
    if let Some(session) = session {
        ctx.act_for(session);
        ctx.guard_scope(services);
        ctx.plugin_id = PluginId::new(plugin_id).ok();
    }
    // What the caller settled stays.
    ctx.set_auth_method(crate::services::password::AuthMethod::Plugin);
    let plugin_identity = format!("plugin:{plugin_id}");
    ctx.set_client_id(plugin_identity.clone());
    ctx.set_owned_subscriptions(true);
    ctx.set_effective_permissions(vec![
        DaemonPermission::DaemonRead,
        DaemonPermission::DaemonManage,
        DaemonPermission::TunnelManage,
        DaemonPermission::AccessManage,
        DaemonPermission::WorkspaceRead,
        DaemonPermission::WorkspaceWrite,
        DaemonPermission::WorkspaceManage,
        DaemonPermission::AutomationManage,
        DaemonPermission::HubExecute,
    ]);
    ctx.set_delivery_capabilities(DeliveryCapabilities {
        background_agents: true,
        agent_active_turn_behaviors: true,
        timeline_rewind_operations: true,
        timeline_notifications: true,
        plugin_timeline_items: true,
        timeline_provider_switches: true,
        reasoning_merge_enum: true,
        workspace_waiting_status: true,
        workspace_archive_warnings: true,
        projectless_workspaces: true,
        ..Default::default()
    });
    let mut server_info = services.server_info().clone();
    server_info.source_id = Some(plugin_identity);
    ctx.hosts.hello(&server_info, Some(false), None);
    ctx
}

fn build_subscription(method: &str, payload: Value) -> Result<BuildSubscription, String> {
    match method {
        "session.observe" => {
            let (message, kind, _) = session_message(payload)?;
            let (_, response_type) = OBSERVED
                .iter()
                .find(|(request, _)| *request == kind)
                .ok_or_else(|| format!("Paseo API cannot observe '{kind}'"))?;
            subscription_request(message, response_type, None)
        }
        "events.observe" => {
            let mut options = object(&payload)?;
            let events = options
                .get("events")
                .cloned()
                .filter(Value::is_array)
                .ok_or_else(|| "events.observe requires an events array".to_owned())?;
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert(
                "type".into(),
                json!("session.events.set_subscription.request"),
            );
            message.insert("requestId".into(), json!(request_id));
            message.insert("events".into(), events);
            copy_fields(&mut message, &options, &["notifications"]);
            subscription_request(message, "session.events.set_subscription.response", None)
        }
        "hosts.observe" => {
            let request_id = uuid::Uuid::new_v4().to_string();
            let mut message = Map::new();
            message.insert("type".into(), json!("hosts.list.request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("observe".into(), json!(true));
            subscription_request(message, "hosts.list.response", None)
        }
        "agents.create" => {
            let message = agents_create_message(&payload, true)?;
            let key = message
                .get("idempotencyKey")
                .and_then(Value::as_str)
                .map(str::to_owned);
            subscription_request(message, "agent.create.response", key)
        }
        "workspaces.create" => {
            let message = workspaces_create_message(&payload, true)?;
            let key = message
                .get("idempotencyKey")
                .and_then(Value::as_str)
                .map(str::to_owned);
            subscription_request(message, "workspace.create.response", key)
        }
        "agents.list" => {
            let mut options = object(&payload)?;
            let subscribe = options.remove("subscribe").filter(|value| !value.is_null());
            let Some(subscribe) = subscribe else {
                return Err("agents.list subscription requires subscribe".into());
            };
            if matches!(subscribe, Value::Bool(false)) {
                return Err("agents.list subscription requires subscribe".into());
            }
            if subscribe
                .as_object()
                .and_then(|object| object.get("subscriptionId"))
                .is_some_and(|value| !value.is_null())
            {
                return Err("Subscription IDs are assigned by the host".into());
            }
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert("type".into(), json!("fetch_agents_request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("subscribe".into(), json!({}));
            copy_fields(
                &mut message,
                &options,
                &[
                    "scope",
                    "filter",
                    "order",
                    "sort",
                    "page",
                    "sync",
                    "includeBackground",
                ],
            );
            subscription_request(message, "fetch_agents_response", None)
        }
        "workspaces.list" => {
            let mut options = object(&payload)?;
            let subscribe = options.remove("subscribe").filter(|value| !value.is_null());
            let Some(subscribe) = subscribe else {
                return Err("workspaces.list subscription requires subscribe".into());
            };
            if matches!(subscribe, Value::Bool(false)) {
                return Err("workspaces.list subscription requires subscribe".into());
            }
            if subscribe
                .as_object()
                .and_then(|object| object.get("subscriptionId"))
                .is_some_and(|value| !value.is_null())
            {
                return Err("Subscription IDs are assigned by the host".into());
            }
            let request_id = take_request_id(&mut options)?;
            let mut message = Map::new();
            message.insert("type".into(), json!("fetch_workspaces_request"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("subscribe".into(), json!({}));
            copy_fields(
                &mut message,
                &options,
                &["filter", "sort", "page", "sync", "includeBackground"],
            );
            subscription_request(message, "fetch_workspaces_response", None)
        }
        other => Err(format!(
            "Paseo API subscription '{other}' is not supported by the paseo-rs plugin runtime"
        )),
    }
}

fn subscription_request(
    message: Map<String, Value>,
    response_type: &'static str,
    creation_key: Option<String>,
) -> Result<BuildSubscription, String> {
    let request_id = message
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Paseo API request is missing requestId".to_owned())?
        .to_owned();
    let inbound: SessionInboundMessage = serde_json::from_value(Value::Object(message))
        .map_err(|error| format!("Invalid Paseo API request: {error}"))?;
    Ok(BuildSubscription {
        inbound,
        response_type,
        request_id,
        creation_key,
    })
}

enum SnapshotOutcome {
    Snapshot(Value),
    Failed(String),
    Closed,
}

async fn serve_subscription<F>(
    mut frames: tokio::sync::mpsc::Receiver<OutboundFrame>,
    response_type: &'static str,
    request_id: String,
    subscription_id: u64,
    deliver: PaseoDeliver,
    dispatch: F,
) where
    F: std::future::Future<Output = ()>,
{
    let frames_task = async move {
        let snapshot = match read_subscription_snapshot(
            &mut frames,
            response_type,
            &request_id,
            &deliver,
            subscription_id,
        )
        .await
        {
            SnapshotOutcome::Snapshot(snapshot) => snapshot,
            SnapshotOutcome::Failed(error) => {
                deliver(PaseoDelivery::Subscribed {
                    subscription_id,
                    result: Err(error),
                });
                return;
            }
            SnapshotOutcome::Closed => return,
        };
        if !deliver(PaseoDelivery::Subscribed {
            subscription_id,
            result: Ok(snapshot),
        }) {
            return;
        }
        let mut connected = true;
        while let Some(frame) = frames.recv().await {
            let OutboundFrame::Text(text) = frame else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(event) = value.get("message").cloned() else {
                continue;
            };
            if !deliver(PaseoDelivery::Event {
                subscription_id,
                event,
            }) {
                connected = false;
                break;
            }
        }
        if connected {
            deliver(PaseoDelivery::Closed {
                subscription_id,
                error: None,
            });
        }
    };
    tokio::join!(dispatch, frames_task);
}

async fn read_subscription_snapshot(
    frames: &mut tokio::sync::mpsc::Receiver<OutboundFrame>,
    response_type: &str,
    request_id: &str,
    deliver: &PaseoDeliver,
    subscription_id: u64,
) -> SnapshotOutcome {
    loop {
        let Some(frame) = frames.recv().await else {
            return SnapshotOutcome::Failed(
                "No response from daemon for Paseo API request".to_owned(),
            );
        };
        let OutboundFrame::Text(text) = frame else {
            continue;
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                return SnapshotOutcome::Failed(format!("Invalid Paseo API response: {error}"));
            }
        };
        let message = value.get("message").cloned().unwrap_or(value);
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        if kind == "rpc_error"
            && payload.get("requestId").and_then(Value::as_str) == Some(request_id)
        {
            return SnapshotOutcome::Failed(
                payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Paseo API request failed")
                    .to_owned(),
            );
        }
        if kind == response_type {
            let matches_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .is_none_or(|id| id == request_id);
            if matches_id {
                return SnapshotOutcome::Snapshot(payload);
            }
        }
        if !deliver(PaseoDelivery::Event {
            subscription_id,
            event: message,
        }) {
            return SnapshotOutcome::Closed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn subscription_reads_frames_while_dispatch_is_running() {
        let (deliveries_tx, deliveries_rx) = std::sync::mpsc::channel();
        let deliveries_tx = Mutex::new(deliveries_tx);
        let deliver: PaseoDeliver = Arc::new(move |delivery| {
            deliveries_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .send(delivery)
                .is_ok()
        });
        let (_disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, frames) = outbound_channel(256, disconnect_rx);
        let dispatch = async move {
            let response = json!({
                "message": {
                    "type": "fetch_agents_response",
                    "payload": {
                        "requestId": "req-1",
                        "entries": [],
                        "pageInfo": {"hasMore": false, "nextCursor": null}
                    }
                }
            });
            assert!(outbound.send_text(response.to_string()).await);
            for revision in 0..300 {
                let update = json!({
                    "message": {
                        "type": "agent_update",
                        "payload": {"revision": revision}
                    }
                });
                if !outbound.send_text(update.to_string()).await {
                    break;
                }
            }
        };
        let started = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_subscription(
                frames,
                "fetch_agents_response",
                "req-1".to_owned(),
                7,
                deliver,
                dispatch,
            ),
        )
        .await
        .expect("subscription service should finish");
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "subscription frames waited for dispatch: {:?}",
            started.elapsed()
        );
        let deliveries: Vec<PaseoDelivery> = deliveries_rx.try_iter().collect();
        assert!(
            matches!(
                deliveries.first(),
                Some(PaseoDelivery::Subscribed {
                    subscription_id: 7,
                    result: Ok(_)
                })
            ),
            "{deliveries:?}"
        );
        assert_eq!(
            deliveries
                .iter()
                .filter(|delivery| matches!(delivery, PaseoDelivery::Event { .. }))
                .count(),
            300
        );
    }

    #[test]
    fn paseo_host_field_is_extracted_from_objects_only() {
        let (payload, host) =
            extract_paseo_host(json!({"workspaceId": "w", "$paseoHost": "host-1"})).unwrap();
        assert_eq!(host.as_deref(), Some("host-1"));
        assert_eq!(payload, json!({"workspaceId": "w"}));

        let (payload, host) = extract_paseo_host(json!({"workspaceId": "w"})).unwrap();
        assert_eq!(host, None);
        assert_eq!(payload, json!({"workspaceId": "w"}));

        assert!(extract_paseo_host(json!({"$paseoHost": 7})).is_err());
    }

    fn test_host() -> (Arc<PaseoHost>, ServicesCell) {
        let services: ServicesCell = Arc::new(OnceLock::new());
        let host = Arc::new(PaseoHost::new(
            Arc::clone(&services),
            "plugin-test".to_owned(),
            Arc::new(|_| true),
        ));
        (host, services)
    }

    #[tokio::test]
    async fn unknown_paseo_host_is_closed_for_calls_and_subscriptions() {
        let (host, services) = test_host();
        let error = call(
            Arc::clone(&host),
            services,
            "plugin-test",
            "agents.list".to_owned(),
            json!({"$paseoHost": "missing"}),
        )
        .await
        .unwrap_err();
        assert_eq!(error, HOST_CLIENT_CLOSED);

        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&deliveries);
        let subscribed_host = Arc::new(PaseoHost::new(
            Arc::new(OnceLock::new()),
            "plugin-test".to_owned(),
            Arc::new(move |delivery| {
                captured
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(delivery);
                true
            }),
        ));
        subscribed_host.subscribe(
            42,
            "agents.list".to_owned(),
            json!({"subscribe": {}, "$paseoHost": "missing"}),
        );
        let deliveries = deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            matches!(
                deliveries.first(),
                Some(PaseoDelivery::Subscribed {
                    subscription_id: 42,
                    result: Err(error)
                }) if error == HOST_CLIENT_CLOSED
            ),
            "{deliveries:?}"
        );
    }

    #[tokio::test]
    async fn hosts_client_close_unknown_host_is_idempotent() {
        let (host, services) = test_host();
        let result = call(
            host,
            services,
            "plugin-test",
            "hosts.client.close".to_owned(),
            json!({"hostId": "missing"}),
        )
        .await
        .unwrap();
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn hosts_client_open_failure_returns_json_error() {
        let (host, services) = test_host();
        let error = call(
            host,
            services,
            "plugin-test",
            "hosts.client.open".to_owned(),
            json!({"serverId": "missing"}),
        )
        .await
        .unwrap_err();
        let value: Value = serde_json::from_str(&error).expect("JSON error payload");
        assert_eq!(value["serverId"], "missing");
        assert_eq!(value["code"], "host_offline");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
    }

    #[tokio::test]
    async fn route_open_rpc_error_preserves_code_in_error_json() {
        let (_cancel, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, disconnect_rx);
        assert!(
            outbound
                .send_text(
                    json!({
                        "type": "session",
                        "message": {
                            "type": "rpc_error",
                            "payload": {
                                "requestId": "req-1",
                                "requestType": "hosts.route.open.request",
                                "error": "Unknown host missing",
                                "code": "host_unknown"
                            }
                        }
                    })
                    .to_string()
                )
                .await
        );
        let failure = wait_route_opened(
            &mut frames,
            "req-1",
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code, "host_unknown");
        assert_eq!(failure.message, "Unknown host missing");
        let value: Value = serde_json::from_str(&open_failure_json("missing", failure)).unwrap();
        assert_eq!(
            value,
            json!({
                "message": "Unknown host missing",
                "code": "host_unknown",
                "serverId": "missing"
            })
        );
    }

    #[tokio::test]
    async fn route_closed_during_status_handshake_preserves_code() {
        let (_cancel, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, disconnect_rx);
        assert!(
            outbound
                .send_text(
                    json!({
                        "type": "session",
                        "message": {
                            "type": "hosts.route.closed",
                            "payload": {
                                "subscriptionId": "route-1",
                                "code": "server_id_mismatch",
                                "message": "Host identity changed; explicit replacement required"
                            }
                        }
                    })
                    .to_string()
                )
                .await
        );
        let failure = wait_route_status(&mut frames, "route-1", "server-1")
            .await
            .unwrap_err();
        assert_eq!(failure.code, "server_id_mismatch");
        assert_eq!(
            failure.message,
            "Host identity changed; explicit replacement required"
        );

        let (_cancel, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, disconnect_rx);
        assert!(
            outbound
                .send_text(
                    json!({
                        "type": "session",
                        "message": {
                            "type": "hosts.route.closed",
                            "payload": {
                                "subscriptionId": "route-2",
                                "message": "Host route closed"
                            }
                        }
                    })
                    .to_string()
                )
                .await
        );
        let failure = wait_route_status(&mut frames, "route-2", "server-1")
            .await
            .unwrap_err();
        assert_eq!(failure.code, "host_offline");
        assert_eq!(failure.message, "Host route closed");
    }

    #[tokio::test]
    async fn host_scope_correlates_requests_subscriptions_and_close() {
        let (disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, _frames) = outbound_channel(4, disconnect_rx.clone());
        let ctx = SessionContext::new(1, outbound, disconnect_rx);
        let (wire_tx, mut wire_rx) = mpsc::unbounded_channel::<String>();
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&deliveries);
        let deliver: PaseoDeliver = Arc::new(move |delivery| {
            captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(delivery);
            true
        });
        let reader_abort = tokio::spawn(async {}).abort_handle();
        let sender_abort = tokio::spawn(async {}).abort_handle();
        let scope = Arc::new(HostScope {
            server_id: "server-1".into(),
            scope_id: "scope-1".into(),
            services: Weak::new(),
            plugin_id: "plugin-test".into(),
            session: None,
            handle: tokio::runtime::Handle::current(),
            route: Mutex::new(Some(ActiveRoute {
                features: Value::Null,
                route_id: "route-1".into(),
                ctx,
                disconnect,
                outbound: wire_tx,
                reader: reader_abort,
                sender_task: sender_abort,
            })),
            state: Mutex::new(HostScopeState::default()),
            reconnect: Mutex::new(None),
        });

        let mut rx = scope
            .begin_request("req-1", "fetch_agents_response")
            .unwrap();
        assert!(scope.send_wire("wire-request".into()).is_ok());
        assert_eq!(wire_rx.recv().await.as_deref(), Some("wire-request"));
        scope.handle_message(json!({"type": "agent_update", "payload": {"revision": 1}}));
        scope.handle_message(json!({
            "type": "fetch_agents_response",
            "payload": {"requestId": "req-1", "entries": []}
        }));
        let response = rx.recv().await.unwrap();
        assert_eq!(response["type"], "fetch_agents_response");
        assert!(rx.try_recv().is_err());

        let request = BuildSubscription {
            inbound: serde_json::from_value(json!({
                "type": "session.events.set_subscription.request",
                "requestId": "sub-req",
                "events": ["project.update"]
            }))
            .unwrap(),
            response_type: "session.events.set_subscription.response",
            request_id: "sub-req".into(),
            creation_key: None,
        };
        scope
            .start_subscription(9, &request, Arc::clone(&deliver))
            .unwrap();
        let _ = wire_rx.recv().await.unwrap();
        scope.handle_message(json!({
            "type": "session.events.set_subscription.response",
            "payload": {"requestId": "sub-req", "subscriptionId": "remote-sub"}
        }));
        scope.handle_message(json!({
            "type": "project.update",
            "payload": {"subscriptionId": "remote-sub", "kind": "upsert", "label": "x"}
        }));
        scope.handle_message(json!({
            "type": "project.update",
            "payload": {"subscriptionId": "other-sub", "kind": "upsert"}
        }));
        {
            let deliveries = deliveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(
                matches!(
                    deliveries.first(),
                    Some(PaseoDelivery::Subscribed {
                        subscription_id: 9,
                        result: Ok(value)
                    }) if value["subscriptionId"] == "remote-sub"
                ),
                "{deliveries:?}"
            );
            assert!(
                matches!(
                    deliveries.get(1),
                    Some(PaseoDelivery::Event {
                        subscription_id: 9,
                        event
                    }) if event["payload"]["label"] == "x"
                ),
                "{deliveries:?}"
            );
            assert_eq!(deliveries.len(), 2);
        }

        scope.release_subscription(9);
        let release_wire = wire_rx.recv().await.unwrap();
        let release: Value = serde_json::from_str(&release_wire).unwrap();
        assert_eq!(release["type"], "session");
        assert_eq!(release["message"]["type"], "subscription.release.request");
        assert_eq!(release["message"]["subscriptionId"], "remote-sub");

        let mut pending = scope
            .begin_request("req-2", "get_daemon_config_response")
            .unwrap();
        scope
            .start_subscription(10, &request, Arc::clone(&deliver))
            .unwrap();
        let _ = wire_rx.recv().await.unwrap();
        scope.handle_message(json!({
            "type": "session.events.set_subscription.response",
            "payload": {"requestId": "sub-req", "subscriptionId": "remote-sub-2"}
        }));
        scope.close();
        assert!(scope.is_closed());
        assert!(pending.recv().await.is_none());
        let deliveries = deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            deliveries.iter().any(|delivery| matches!(
                delivery,
                PaseoDelivery::Closed {
                    subscription_id: 10,
                    error: Some(error)
                } if error == HOST_CLIENT_CLOSED
            )),
            "{deliveries:?}"
        );
    }

    fn test_host_scope_with_route() -> (Arc<HostScope>, mpsc::UnboundedReceiver<String>) {
        let (disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, _frames) = outbound_channel(4, disconnect_rx.clone());
        let ctx = SessionContext::new(1, outbound, disconnect_rx);
        let (wire_tx, wire_rx) = mpsc::unbounded_channel::<String>();
        let reader_abort = tokio::spawn(async {}).abort_handle();
        let sender_abort = tokio::spawn(async {}).abort_handle();
        let scope = Arc::new(HostScope {
            server_id: "server-1".into(),
            scope_id: "scope-1".into(),
            services: Weak::new(),
            plugin_id: "plugin-test".into(),
            session: None,
            handle: tokio::runtime::Handle::current(),
            route: Mutex::new(Some(ActiveRoute {
                features: Value::Null,
                route_id: "route-1".into(),
                ctx,
                disconnect,
                outbound: wire_tx,
                reader: reader_abort,
                sender_task: sender_abort,
            })),
            state: Mutex::new(HostScopeState::default()),
            reconnect: Mutex::new(None),
        });
        (scope, wire_rx)
    }

    async fn next_route_wire(rx: &mut mpsc::UnboundedReceiver<String>) -> Value {
        let text = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("route wire timeout")
            .expect("route wire closed");
        serde_json::from_str(&text).expect("route wire JSON")
    }

    #[tokio::test]
    async fn remote_agent_handle_methods_route_to_the_host_scope() {
        let (host, services) = test_host();
        let (scope, mut wire_rx) = test_host_scope_with_route();
        host.hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("host-1".to_owned(), Arc::clone(&scope));
        let item = json!({
            "type": "plugin",
            "id": "item-1",
            "kind": "note",
            "version": 1,
            "data": {"message": "hello"},
        });

        let append_host = Arc::clone(&host);
        let append_services = Arc::clone(&services);
        let append_item = item.clone();
        let append = tokio::spawn(async move {
            call(
                append_host,
                append_services,
                "plugin-test",
                "agents.timeline.append".to_owned(),
                json!({
                    "agentId": "agent-1",
                    "item": append_item,
                    "$paseoHost": "host-1",
                }),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        assert_eq!(wire["type"], "session");
        let message = &wire["message"];
        assert_eq!(message["type"], "agent.timeline.append.request");
        let request_id = message["requestId"].as_str().expect("requestId").to_owned();
        assert_eq!(message["agentId"], "agent-1");
        assert_eq!(message["item"], item);
        scope.handle_message(json!({
            "type": "agent.timeline.append.response",
            "payload": {"requestId": request_id, "seq": 7, "epoch": "epoch-1"}
        }));
        let result = append.await.unwrap().unwrap();
        assert_eq!(result, json!({"seq": 7, "epoch": "epoch-1"}));

        let refetch_host = Arc::clone(&host);
        let refetch_services = Arc::clone(&services);
        let refetch = tokio::spawn(async move {
            call(
                refetch_host,
                refetch_services,
                "plugin-test",
                "agents.timeline.refetch".to_owned(),
                json!({
                    "agentId": "agent-1",
                    "options": {
                        "direction": "tail",
                        "limit": 2,
                        "requestId": "refetch-1",
                        "wholeTurns": true,
                    },
                    "$paseoHost": "host-1",
                }),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        let message = &wire["message"];
        assert_eq!(message["type"], "fetch_agent_timeline_request");
        assert_eq!(message["requestId"], "refetch-1");
        assert_eq!(message["agentId"], "agent-1");
        assert_eq!(message["direction"], "tail");
        assert_eq!(message["limit"], 2);
        assert_eq!(message["wholeTurns"], true);
        scope.handle_message(json!({
            "type": "fetch_agent_timeline_response",
            "payload": {
                "requestId": "refetch-1",
                "agentId": "agent-1",
                "entries": [{"seq": 1}],
                "error": null,
            }
        }));
        let result = refetch.await.unwrap().unwrap();
        assert_eq!(result["entries"][0]["seq"], 1);
        assert_eq!(result["error"], Value::Null);

        let refetch_error_host = Arc::clone(&host);
        let refetch_error_services = Arc::clone(&services);
        let refetch_error = tokio::spawn(async move {
            call(
                refetch_error_host,
                refetch_error_services,
                "plugin-test",
                "agents.timeline.refetch".to_owned(),
                json!({
                    "agentId": "agent-1",
                    "options": {"requestId": "refetch-2"},
                    "$paseoHost": "host-1",
                }),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        let message = &wire["message"];
        assert_eq!(message["type"], "fetch_agent_timeline_request");
        assert_eq!(message["requestId"], "refetch-2");
        scope.handle_message(json!({
            "type": "fetch_agent_timeline_response",
            "payload": {
                "requestId": "refetch-2",
                "agentId": "agent-1",
                "entries": [],
                "error": "Unknown agent 'agent-1'",
            }
        }));
        let error = refetch_error.await.unwrap().unwrap_err();
        assert_eq!(error, "Unknown agent 'agent-1'");

        let send_host = Arc::clone(&host);
        let send_services = Arc::clone(&services);
        let send = tokio::spawn(async move {
            call(
                send_host,
                send_services,
                "plugin-test",
                "agents.send".to_owned(),
                json!({
                    "agentId": "agent-1",
                    "text": "hello",
                    "options": {"messageId": "message-1", "activeTurnBehavior": "queue"},
                    "$paseoHost": "host-1",
                }),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        let message = &wire["message"];
        assert_eq!(message["type"], "send_agent_message_request");
        let request_id = message["requestId"].as_str().expect("requestId").to_owned();
        assert!(!request_id.is_empty());
        assert_eq!(message["agentId"], "agent-1");
        assert_eq!(message["text"], "hello");
        assert_eq!(message["messageId"], "message-1");
        assert_eq!(message["activeTurnBehavior"], "queue");
        scope.handle_message(json!({
            "type": "send_agent_message_response",
            "payload": {
                "requestId": request_id,
                "agentId": "agent-1",
                "accepted": true,
                "error": null,
            }
        }));
        let result = send.await.unwrap().unwrap();
        assert_eq!(result, json!({}));

        let send_reject_host = Arc::clone(&host);
        let send_reject_services = Arc::clone(&services);
        let send_reject = tokio::spawn(async move {
            call(
                send_reject_host,
                send_reject_services,
                "plugin-test",
                "agents.send".to_owned(),
                json!({
                    "agentId": "agent-1",
                    "text": "hello",
                    "$paseoHost": "host-1",
                }),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        let message = &wire["message"];
        assert_eq!(message["type"], "send_agent_message_request");
        let request_id = message["requestId"].as_str().expect("requestId").to_owned();
        assert!(
            message["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        scope.handle_message(json!({
            "type": "send_agent_message_response",
            "payload": {
                "requestId": request_id,
                "agentId": "agent-1",
                "accepted": false,
                "error": "Unknown agent 'agent-1'",
            }
        }));
        let error = send_reject.await.unwrap().unwrap_err();
        assert_eq!(error, "Unknown agent 'agent-1'");

        let permission = call(
            Arc::clone(&host),
            Arc::clone(&services),
            "plugin-test",
            "agents.respondToPermission".to_owned(),
            json!({
                "agentId": "agent-1",
                "requestId": "perm-1",
                "response": {"behavior": "allow"},
                "$paseoHost": "host-1",
            }),
        )
        .await
        .unwrap();
        assert_eq!(permission, json!({}));
        let wire = next_route_wire(&mut wire_rx).await;
        let message = &wire["message"];
        assert_eq!(message["type"], "agent_permission_response");
        assert_eq!(message["agentId"], "agent-1");
        assert_eq!(message["requestId"], "perm-1");
        assert_eq!(message["response"], json!({"behavior": "allow"}));
        assert!(
            scope.lock_state().pending.is_empty(),
            "respondToPermission must not wait for a response"
        );
        assert!(wire_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn remote_agent_handle_methods_reject_local_backend() {
        let (host, services) = test_host();
        for method in [
            "agents.timeline.append",
            "agents.timeline.refetch",
            "agents.send",
            "agents.respondToPermission",
        ] {
            let error = call(
                Arc::clone(&host),
                Arc::clone(&services),
                "plugin-test",
                method.to_owned(),
                json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(
                error,
                format!("{method} is only available for remote host clients")
            );
        }
    }

    #[test]
    fn route_status_matches_upstream_handshake_error_codes() {
        let rejected = json!({"type": "hello.rejected", "message": "nope"});
        let failure = check_route_status(&rejected, "server-1").unwrap_err();
        assert_eq!(failure.code, "authentication_failed");
        assert_eq!(failure.message, "Replace the host credentials");

        let mismatch = json!({
            "type": "session",
            "message": {
                "type": "status",
                "payload": {
                    "status": "server_info",
                    "serverId": "server-other",
                    "features": {"connectedHosts": true},
                },
            },
        });
        let failure = check_route_status(&mismatch, "server-1").unwrap_err();
        assert_eq!(failure.code, "server_id_mismatch");
        assert_eq!(
            failure.message,
            "Host identity changed; explicit replacement required"
        );

        let unsupported = json!({
            "type": "session",
            "message": {
                "type": "status",
                "payload": {
                    "status": "server_info",
                    "serverId": "server-1",
                    "features": {"connectedHosts": false},
                },
            },
        });
        let failure = check_route_status(&unsupported, "server-1").unwrap_err();
        assert_eq!(failure.code, "unsupported_capability");
        assert_eq!(failure.message, "Update the destination daemon");

        let verified = json!({
            "type": "session",
            "message": {
                "type": "status",
                "payload": {
                    "status": "server_info",
                    "serverId": "server-1",
                    "features": {"connectedHosts": true},
                },
            },
        });
        assert!(matches!(
            check_route_status(&verified, "server-1").unwrap(),
            RouteStatus::Verified(_)
        ));
    }

    #[tokio::test]
    async fn hosts_client_open_from_remote_scope_relays_route_open() {
        let (host, services) = test_host();
        let (scope, mut wire_rx) = test_host_scope_with_route();
        host.hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("host-1".to_owned(), Arc::clone(&scope));

        let open_host = Arc::clone(&host);
        let open_services = Arc::clone(&services);
        let open = tokio::spawn(async move {
            call(
                open_host,
                open_services,
                "plugin-test",
                "hosts.client.open".to_owned(),
                json!({"serverId": "server-b", "$paseoHost": "host-1"}),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        assert_eq!(wire["type"], "session");
        let message = &wire["message"];
        assert_eq!(message["type"], "hosts.route.open.request");
        assert_eq!(message["serverId"], "server-b");
        assert!(
            message["scopeId"]
                .as_str()
                .is_some_and(|scope_id| !scope_id.is_empty())
        );
        let request_id = message["requestId"].as_str().expect("requestId").to_owned();
        scope.handle_message(json!({
            "type": "rpc_error",
            "payload": {
                "requestId": request_id,
                "requestType": "hosts.route.open.request",
                "code": "unsupported_capability",
                "error": HOST_ONE_HOP_MESSAGE,
            }
        }));
        let error = open.await.unwrap().unwrap_err();
        let value: Value = serde_json::from_str(&error).expect("JSON error payload");
        assert_eq!(
            value,
            json!({
                "message": HOST_ONE_HOP_MESSAGE,
                "code": "unsupported_capability",
                "serverId": "server-b",
            })
        );
        {
            let hosts = host
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(hosts.len(), 1, "remote open must not register a new scope");
        }

        let open_host = Arc::clone(&host);
        let open_services = Arc::clone(&services);
        let open = tokio::spawn(async move {
            call(
                open_host,
                open_services,
                "plugin-test",
                "hosts.client.open".to_owned(),
                json!({"serverId": "server-b", "$paseoHost": "host-1"}),
            )
            .await
        });
        let wire = next_route_wire(&mut wire_rx).await;
        let request_id = wire["message"]["requestId"]
            .as_str()
            .expect("requestId")
            .to_owned();
        scope.handle_message(json!({
            "type": "hosts.route.open.response",
            "payload": {"requestId": request_id, "routeId": "route-remote"},
        }));
        let error = open.await.unwrap().unwrap_err();
        let value: Value = serde_json::from_str(&error).expect("JSON error payload");
        assert_eq!(value["code"], "unsupported_capability");
        assert_eq!(value["message"], HOST_ONE_HOP_MESSAGE);
        let close = next_route_wire(&mut wire_rx).await;
        assert_eq!(close["type"], "session");
        assert_eq!(close["message"]["type"], "hosts.route.close.request");
        assert_eq!(close["message"]["routeId"], "route-remote");
    }

    #[tokio::test]
    async fn hosts_client_open_remote_scope_errors_match_host_backend() {
        let (host, services) = test_host();
        let error = call(
            Arc::clone(&host),
            Arc::clone(&services),
            "plugin-test",
            "hosts.client.open".to_owned(),
            json!({"serverId": "server-b", "$paseoHost": "missing"}),
        )
        .await
        .unwrap_err();
        assert_eq!(error, HOST_CLIENT_CLOSED);

        let (scope, _wire_rx) = test_host_scope_with_route();
        scope.lock_state().reconnecting = true;
        host.hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("host-1".to_owned(), Arc::clone(&scope));
        let error = call(
            Arc::clone(&host),
            Arc::clone(&services),
            "plugin-test",
            "hosts.client.open".to_owned(),
            json!({"serverId": "server-b", "$paseoHost": "host-1"}),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Host server-1 is offline");
    }

    fn test_opened_route(route_id: &str) -> OpenedRoute {
        let (disconnect, disconnect_rx) = watch::channel(false);
        let (outbound, frames) = outbound_channel(4, disconnect_rx.clone());
        let ctx = SessionContext::new(1, outbound, disconnect_rx);
        let (wire_tx, wire_rx) = mpsc::unbounded_channel::<String>();
        OpenedRoute {
            features: Value::Null,
            route_id: route_id.to_owned(),
            ctx,
            disconnect,
            frames,
            outbound: wire_tx,
            wire_rx,
        }
    }

    #[tokio::test]
    async fn route_lost_during_restore_keeps_subscription_for_next_reconnect() {
        let (scope, mut wire_rx) = test_host_scope_with_route();
        let (deliveries_tx, deliveries_rx) = std::sync::mpsc::channel();
        let deliveries_tx = Mutex::new(deliveries_tx);
        let deliver: PaseoDeliver = Arc::new(move |delivery| {
            deliveries_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .send(delivery)
                .is_ok()
        });
        let request = BuildSubscription {
            inbound: serde_json::from_value(json!({
                "type": "session.events.set_subscription.request",
                "requestId": "sub-req",
                "events": ["project.update"]
            }))
            .unwrap(),
            response_type: "session.events.set_subscription.response",
            request_id: "sub-req".into(),
            creation_key: None,
        };
        scope
            .start_subscription(9, &request, Arc::clone(&deliver))
            .unwrap();
        let _ = wire_rx.recv().await.unwrap();
        scope.handle_message(json!({
            "type": "session.events.set_subscription.response",
            "payload": {"requestId": "sub-req", "subscriptionId": "remote-sub"}
        }));
        assert!(matches!(
            deliveries_rx.try_recv(),
            Ok(PaseoDelivery::Subscribed {
                subscription_id: 9,
                ..
            })
        ));

        scope.handle_route_lost("route-1");
        assert!(
            scope
                .complete_reconnect(test_opened_route("route-2"))
                .is_ok()
        );
        {
            let state = scope.lock_state();
            assert!(
                state.pending.values().any(|pending| matches!(
                    pending,
                    Pending::Restore {
                        subscription_id: 9,
                        ..
                    }
                )),
                "expected pending restore after reconnect"
            );
        }

        scope.handle_route_lost("route-2");
        {
            let state = scope.lock_state();
            assert!(state.pending.is_empty());
            assert!(state.remote_subs.is_empty());
            let sub = state
                .subs
                .get(&9)
                .expect("subscription kept after restore loss");
            assert_eq!(sub.remote_id, None);
        }
        assert!(
            !deliveries_rx
                .try_iter()
                .any(|delivery| matches!(delivery, PaseoDelivery::Closed { .. })),
            "restore loss must not close the subscription"
        );

        assert!(
            scope
                .complete_reconnect(test_opened_route("route-3"))
                .is_ok()
        );
        {
            let state = scope.lock_state();
            assert!(
                state.pending.values().any(|pending| matches!(
                    pending,
                    Pending::Restore {
                        subscription_id: 9,
                        ..
                    }
                )),
                "expected restore retry on the next reconnect"
            );
            assert!(state.subs.contains_key(&9));
        }
    }

    #[tokio::test]
    async fn start_request_surfaces_send_wire_offline_error() {
        let (scope, _wire_rx) = test_host_scope_with_route();
        scope
            .route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let inbound = serde_json::from_value(json!({
            "type": "session.events.set_subscription.request",
            "requestId": "req-1",
            "events": ["project.update"]
        }))
        .unwrap();
        let Err(error) = start_request(
            &Backend::Host(Arc::clone(&scope)),
            inbound,
            "req-1",
            "session.events.set_subscription.response",
        )
        .await
        else {
            panic!("start_request without a route must fail");
        };
        assert_eq!(error, "Host server-1 is offline");
        assert_ne!(error, HOST_CLIENT_CLOSED);
        assert!(scope.lock_state().pending.is_empty());
    }

    #[tokio::test]
    async fn hosts_client_close_ignores_paseo_host_and_closes_scope() {
        let (host, services) = test_host();
        let (scope, _wire_rx) = test_host_scope_with_route();
        host.hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("host-1".to_owned(), Arc::clone(&scope));
        let result = call(
            host,
            services,
            "plugin-test",
            "hosts.client.close".to_owned(),
            json!({"hostId": "host-1", "$paseoHost": "other-host"}),
        )
        .await
        .unwrap();
        assert_eq!(result, json!({}));
        assert!(scope.is_closed());
    }
}
