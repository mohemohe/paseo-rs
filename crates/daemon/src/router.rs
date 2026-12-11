use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use paseo_protocol::{
    DaemonPermission, IsoDateTimeString, RpcErrorPayload, SessionInboundMessage,
    SessionOutboundMessage, SessionPongPayload, SubscriptionReleaseResponsePayload, UuidString,
    WSOutboundMessage, encode_ws_outbound,
};
use tokio::sync::{mpsc, watch};
use tokio::time;

use crate::services::DaemonServices;
use crate::services::agent::AgentRequest;
use crate::services::plugin::PluginRequest;
use crate::services::workspace::WorkspaceRequest;

pub(crate) const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// Frames are serialized by one writer task so socket writes never share a
/// `SplitSink`. When the bounded queue is full, sends race connection
/// cancellation and a one-second timeout: a stuck or slow socket can delay the
/// read loop briefly, but never indefinitely. Close frames ignore the
/// cancellation race (they are the shutdown path) while retaining the timeout;
/// once a close frame reaches the writer, the writer emits it and exits, so no
/// later application frame can overtake it on the wire.
#[derive(Debug)]
pub(crate) enum OutboundFrame {
    Text(String),
    Close { code: u16, reason: &'static str },
}

#[derive(Clone)]
pub(crate) struct OutboundSender {
    frames: mpsc::Sender<OutboundFrame>,
    cancellation: watch::Receiver<bool>,
    close_queued: Arc<AtomicBool>,
}

impl OutboundSender {
    pub(crate) async fn send_text(&self, text: String) -> bool {
        self.send_frame(OutboundFrame::Text(text), false).await
    }

    pub(crate) async fn send_close(&self, code: u16, reason: &'static str) -> bool {
        let sent = self
            .send_frame(OutboundFrame::Close { code, reason }, true)
            .await;
        if sent {
            self.close_queued.store(true, Ordering::SeqCst);
        }
        sent
    }

    pub(crate) fn close_was_queued(&self) -> bool {
        self.close_queued.load(Ordering::SeqCst)
    }

    async fn send_frame(&self, frame: OutboundFrame, ignore_cancellation: bool) -> bool {
        if !ignore_cancellation && *self.cancellation.borrow() {
            return false;
        }
        let mut cancellation = self.cancellation.clone();
        let send = self.frames.send(frame);
        let result = time::timeout(OUTBOUND_SEND_TIMEOUT, async {
            tokio::select! {
                result = send => result.ok(),
                _ = cancellation.wait_for(|cancelled| *cancelled), if !ignore_cancellation => None,
            }
        })
        .await;
        matches!(result, Ok(Some(())))
    }
}

pub(crate) fn outbound_channel(
    capacity: usize,
    cancellation: watch::Receiver<bool>,
) -> (OutboundSender, mpsc::Receiver<OutboundFrame>) {
    let (frames, receiver) = mpsc::channel(capacity);
    (
        OutboundSender {
            frames,
            cancellation,
            close_queued: Arc::new(AtomicBool::new(false)),
        },
        receiver,
    )
}

pub(crate) type SubscriptionReleaseFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub(crate) type SubscriptionReleaseHandle =
    Box<dyn FnOnce() -> SubscriptionReleaseFuture + Send + 'static>;

#[derive(Default)]
pub(crate) struct SubscriptionRegistry {
    releases: Mutex<HashMap<String, SubscriptionReleaseHandle>>,
}

impl SubscriptionRegistry {
    fn register(
        &self,
        subscription_id: String,
        release: SubscriptionReleaseHandle,
    ) -> Option<SubscriptionReleaseHandle> {
        self.releases
            .lock()
            .expect("subscription registry mutex poisoned")
            .insert(subscription_id, release)
    }

    fn take(&self, subscription_id: &str) -> Option<SubscriptionReleaseHandle> {
        self.releases
            .lock()
            .expect("subscription registry mutex poisoned")
            .remove(subscription_id)
    }
}

#[derive(Clone)]
pub(crate) struct SessionContext {
    connection_id: u64,
    outbound: OutboundSender,
    subscriptions: Arc<SubscriptionRegistry>,
    disconnect: watch::Receiver<bool>,
    effective_permissions: Arc<OnceLock<Vec<DaemonPermission>>>,
}

impl SessionContext {
    pub(crate) fn new(
        connection_id: u64,
        outbound: OutboundSender,
        disconnect: watch::Receiver<bool>,
    ) -> Self {
        Self {
            connection_id,
            outbound,
            subscriptions: Arc::new(SubscriptionRegistry::default()),
            disconnect,
            effective_permissions: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn set_effective_permissions(&self, permissions: Vec<DaemonPermission>) {
        let _ = self.effective_permissions.set(permissions);
    }

    pub(crate) fn allows_inbound(&self, message: &SessionInboundMessage) -> bool {
        let Some(permissions) = self.effective_permissions.get() else {
            return false;
        };
        match required_permission_for_inbound(message) {
            InboundPermissionRequirement::None => true,
            InboundPermissionRequirement::Any(required) => required
                .iter()
                .any(|permission| permissions.contains(permission)),
        }
    }

    pub(crate) fn connection_id(&self) -> u64 {
        self.connection_id
    }

    pub(crate) fn outbound(&self) -> OutboundSender {
        self.outbound.clone()
    }

    pub(crate) fn disconnect_watch(&self) -> watch::Receiver<bool> {
        self.disconnect.clone()
    }

    pub(crate) fn register_subscription(
        &self,
        subscription_id: String,
        release: SubscriptionReleaseHandle,
    ) -> Option<SubscriptionReleaseHandle> {
        self.subscriptions.register(subscription_id, release)
    }

    pub(crate) fn take_subscription_release(
        &self,
        subscription_id: &str,
    ) -> Option<SubscriptionReleaseHandle> {
        self.subscriptions.take(subscription_id)
    }

    pub(crate) async fn send_session(&self, message: SessionOutboundMessage) -> bool {
        let outbound = WSOutboundMessage::Session { message };
        let text = encode_ws_outbound(&outbound).expect("protocol outbound values serialize");
        self.outbound.send_text(text).await
    }

    pub(crate) async fn send_rpc_error(
        &self,
        request_id: impl Into<String>,
        request_type: Option<String>,
        error: impl Into<String>,
        code: Option<String>,
    ) -> bool {
        self.send_session(SessionOutboundMessage::RpcError {
            payload: Box::new(RpcErrorPayload {
                request_id: request_id.into(),
                request_type,
                error: error.into(),
                code,
            }),
        })
        .await
    }

    pub(crate) async fn send_activity_log_error(&self, content: impl Into<String>) -> bool {
        let content: String = content.into();
        let id = UuidString::new(uuid::Uuid::new_v4().to_string())
            .expect("generated activity ids are UUIDs");
        let timestamp = IsoDateTimeString::new(iso8601_utc_now())
            .expect("generated activity timestamps are ISO datetimes");
        let response = serde_json::json!({
            "type": "session",
            "message": {
                "type": "activity_log",
                "payload": {
                    "id": id,
                    "timestamp": timestamp,
                    "type": "error",
                    "content": content,
                },
            },
        });
        self.outbound.send_text(response.to_string()).await
    }
}

const DAEMON_READ_PERMISSION: &[DaemonPermission] = &[DaemonPermission::DaemonRead];
const DAEMON_MANAGE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::DaemonManage];
const WORKSPACE_MANAGE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::WorkspaceManage];
const WORKSPACE_WRITE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::WorkspaceWrite];
const WORKSPACE_READ_OR_HUB_EXECUTE: &[DaemonPermission] = &[
    DaemonPermission::WorkspaceRead,
    DaemonPermission::HubExecute,
];
const WORKSPACE_WRITE_OR_HUB_EXECUTE: &[DaemonPermission] = &[
    DaemonPermission::WorkspaceWrite,
    DaemonPermission::HubExecute,
];

enum InboundPermissionRequirement {
    None,
    Any(&'static [DaemonPermission]),
}

fn required_permission_for_inbound(
    message: &SessionInboundMessage,
) -> InboundPermissionRequirement {
    match message {
        SessionInboundMessage::Ping { .. } => {
            InboundPermissionRequirement::Any(DAEMON_READ_PERMISSION)
        }
        SessionInboundMessage::SubscriptionRelease { .. } => InboundPermissionRequirement::None,
        SessionInboundMessage::LegacyAgentCreate(_)
        | SessionInboundMessage::AgentCreate(_)
        | SessionInboundMessage::SendAgentMessage(_)
        | SessionInboundMessage::CancelAgent { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::FetchAgents(_)
        | SessionInboundMessage::FetchAgent { .. }
        | SessionInboundMessage::FetchWorkspaces(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::AgentPermissionResponse { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::WorkspaceCreate(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_MANAGE_PERMISSION)
        }
        SessionInboundMessage::PluginCatalogGet(_)
        | SessionInboundMessage::PluginList(_)
        | SessionInboundMessage::PluginLogsGet(_)
        | SessionInboundMessage::PluginDirectoryInstall(_)
        | SessionInboundMessage::PluginDirectoryInspect(_)
        | SessionInboundMessage::PluginSourceInstall(_)
        | SessionInboundMessage::PluginRpcInvoke(_)
        | SessionInboundMessage::PluginRpcSubscribe(_)
        | SessionInboundMessage::PluginReload(_)
        | SessionInboundMessage::PluginEnable(_)
        | SessionInboundMessage::PluginDisable(_)
        | SessionInboundMessage::PluginRemove(_) => {
            InboundPermissionRequirement::Any(DAEMON_MANAGE_PERMISSION)
        }
    }
}

fn inbound_message_type(message: &SessionInboundMessage) -> &'static str {
    match message {
        SessionInboundMessage::Ping { .. } => "ping",
        SessionInboundMessage::SubscriptionRelease { .. } => "subscription.release.request",
        SessionInboundMessage::LegacyAgentCreate(_) => "create_agent_request",
        SessionInboundMessage::AgentCreate(_) => "agent.create.request",
        SessionInboundMessage::WorkspaceCreate(_) => "workspace.create.request",
        SessionInboundMessage::FetchAgents(_) => "fetch_agents_request",
        SessionInboundMessage::FetchWorkspaces(_) => "fetch_workspaces_request",
        SessionInboundMessage::FetchAgent { .. } => "fetch_agent_request",
        SessionInboundMessage::SendAgentMessage(_) => "send_agent_message_request",
        SessionInboundMessage::CancelAgent { .. } => "cancel_agent_request",
        SessionInboundMessage::AgentPermissionResponse { .. } => "agent_permission_response",
        SessionInboundMessage::PluginCatalogGet(_) => "plugin.catalog.get.request",
        SessionInboundMessage::PluginList(_) => "plugin.list.request",
        SessionInboundMessage::PluginLogsGet(_) => "plugin.logs.get.request",
        SessionInboundMessage::PluginDirectoryInstall(_) => "plugin.directory.install.request",
        SessionInboundMessage::PluginDirectoryInspect(_) => "plugin.directory.inspect.request",
        SessionInboundMessage::PluginSourceInstall(_) => "plugin.source.install.request",
        SessionInboundMessage::PluginRpcInvoke(_) => "plugin.rpc.invoke.request",
        SessionInboundMessage::PluginRpcSubscribe(_) => "plugin.rpc.subscribe.request",
        SessionInboundMessage::PluginReload(_) => "plugin.reload.request",
        SessionInboundMessage::PluginEnable(_) => "plugin.enable.request",
        SessionInboundMessage::PluginDisable(_) => "plugin.disable.request",
        SessionInboundMessage::PluginRemove(_) => "plugin.remove.request",
    }
}

fn inbound_request_id(message: &SessionInboundMessage) -> Option<&str> {
    match message {
        SessionInboundMessage::Ping { request_id, .. }
        | SessionInboundMessage::SubscriptionRelease { request_id, .. }
        | SessionInboundMessage::FetchAgent { request_id, .. }
        | SessionInboundMessage::AgentPermissionResponse { request_id, .. } => {
            Some(request_id.as_str())
        }
        SessionInboundMessage::LegacyAgentCreate(payload)
        | SessionInboundMessage::AgentCreate(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::WorkspaceCreate(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchAgents(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchWorkspaces(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::SendAgentMessage(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::CancelAgent { request_id, .. } => request_id.as_deref(),
        SessionInboundMessage::PluginCatalogGet(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginList(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginLogsGet(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDirectoryInstall(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDirectoryInspect(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginSourceInstall(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRpcInvoke(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRpcSubscribe(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginReload(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginEnable(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDisable(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRemove(payload) => Some(payload.request_id.as_str()),
    }
}

async fn send_authorization_denied(ctx: &SessionContext, message: &SessionInboundMessage) {
    let request_id = inbound_request_id(message).filter(|request_id| !request_id.is_empty());
    let Some(request_id) = request_id else {
        return;
    };
    let request_type = inbound_message_type(message);
    let code = if request_type.starts_with("hosts.") {
        "permission_denied"
    } else {
        "access_denied"
    };
    ctx.send_rpc_error(
        request_id,
        Some(request_type.to_owned()),
        format!("Session is not authorized for {request_type}"),
        Some(code.to_owned()),
    )
    .await;
}

pub(crate) async fn dispatch(
    services: Arc<DaemonServices>,
    ctx: SessionContext,
    message: SessionInboundMessage,
) {
    if !ctx.allows_inbound(&message) {
        send_authorization_denied(&ctx, &message).await;
        return;
    }

    match message {
        SessionInboundMessage::Ping {
            request_id,
            client_sent_at,
        } => {
            let server_received_at = unix_time_ms();
            let server_sent_at = unix_time_ms();
            ctx.send_session(SessionOutboundMessage::Pong {
                payload: Box::new(SessionPongPayload {
                    request_id,
                    client_sent_at,
                    server_received_at,
                    server_sent_at,
                }),
            })
            .await;
        }
        SessionInboundMessage::SubscriptionRelease {
            request_id,
            subscription_id,
        } => {
            if let Some(release) = ctx.take_subscription_release(&subscription_id) {
                release().await;
            }
            ctx.send_session(SessionOutboundMessage::SubscriptionReleaseResponse {
                payload: Box::new(SubscriptionReleaseResponsePayload {
                    request_id,
                    subscription_id,
                }),
            })
            .await;
        }
        SessionInboundMessage::LegacyAgentCreate(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::LegacyCreate(payload))
                .await;
        }
        SessionInboundMessage::AgentCreate(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::Create(payload))
                .await;
        }
        SessionInboundMessage::FetchAgents(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::FetchList(payload))
                .await;
        }
        SessionInboundMessage::FetchAgent {
            request_id,
            agent_id,
        } => {
            services
                .agent
                .handle(
                    &ctx,
                    AgentRequest::Fetch {
                        request_id,
                        agent_id,
                    },
                )
                .await;
        }
        SessionInboundMessage::SendAgentMessage(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::Send(payload))
                .await;
        }
        SessionInboundMessage::CancelAgent {
            request_id,
            agent_id,
        } => {
            services
                .agent
                .handle(
                    &ctx,
                    AgentRequest::Cancel {
                        request_id,
                        agent_id,
                    },
                )
                .await;
        }
        SessionInboundMessage::AgentPermissionResponse {
            agent_id,
            request_id,
            response,
        } => {
            services
                .agent
                .handle(
                    &ctx,
                    AgentRequest::PermissionResponse {
                        agent_id,
                        request_id,
                        response,
                    },
                )
                .await;
        }
        SessionInboundMessage::WorkspaceCreate(payload) => {
            services
                .workspace
                .handle(&ctx, WorkspaceRequest::Create(payload))
                .await;
        }
        SessionInboundMessage::FetchWorkspaces(payload) => {
            services
                .workspace
                .handle(&ctx, WorkspaceRequest::Fetch(payload))
                .await;
        }
        SessionInboundMessage::PluginCatalogGet(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::CatalogGet(payload))
                .await;
        }
        SessionInboundMessage::PluginList(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::List(payload))
                .await;
        }
        SessionInboundMessage::PluginLogsGet(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::LogsGet(payload))
                .await;
        }
        SessionInboundMessage::PluginDirectoryInstall(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::DirectoryInstall(payload))
                .await;
        }
        SessionInboundMessage::PluginDirectoryInspect(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::DirectoryInspect(payload))
                .await;
        }
        SessionInboundMessage::PluginSourceInstall(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::SourceInstall(payload))
                .await;
        }
        SessionInboundMessage::PluginRpcInvoke(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::RpcInvoke(payload))
                .await;
        }
        SessionInboundMessage::PluginRpcSubscribe(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::RpcSubscribe(payload))
                .await;
        }
        SessionInboundMessage::PluginReload(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::Reload(payload))
                .await;
        }
        SessionInboundMessage::PluginEnable(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::Enable(payload))
                .await;
        }
        SessionInboundMessage::PluginDisable(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::Disable(payload))
                .await;
        }
        SessionInboundMessage::PluginRemove(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::Remove(payload))
                .await;
        }
    }
}

pub(crate) fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub(crate) fn iso8601_utc_now() -> String {
    iso8601_utc_from_unix_ms(unix_time_ms())
}

pub(crate) fn iso8601_utc_from_unix_ms(milliseconds: i64) -> String {
    let seconds = milliseconds.div_euclid(1_000);
    let milliseconds = milliseconds.rem_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, minute, second, milliseconds
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let days = days_since_epoch + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + if month <= 2 { 1 } else { 0 }, month, day)
}
