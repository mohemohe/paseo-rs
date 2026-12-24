use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use paseo_protocol::frame_transport::FrameTransportConfig;
use paseo_protocol::{
    DaemonPermission, DaemonUpdateResult, IsoDateTimeString, RequiredNullable, RestartRequestedAck,
    RpcErrorPayload, SessionEventSubscription, SessionInboundMessage, SessionOutboundMessage,
    SessionPongPayload, SubscriptionReleaseResponsePayload, UsageListReportsRequestPayload,
    UsageListReportsResponsePayload, UsageListReportsUpdatePayload, UuidString, WSOutboundMessage,
    encode_ws_outbound,
};
use tokio::sync::{mpsc, watch};
use tokio::time;

use crate::services::DaemonServices;
use crate::services::access::grant::{Grant, Needs};
use crate::services::access::{Access, Principal, Requirement, scope};
use crate::services::agent::AgentRequest;
use crate::services::browser::BROWSER_HOST;
use crate::services::git::requests::CheckoutMutation;
use crate::services::plugin::{Limits, PluginRequest, caller};
use crate::services::workspace::{ArchiveAction, ArchiveChecks, WorkspaceRequest};

/// Upstream `FrameTransport` byte limit for the logical outbound queue
/// (`MAX_WEBSOCKET_MESSAGE_BYTES`: `100 * 1024 * 1024`).
pub(crate) const MAX_OUTBOUND_QUEUE_BYTES: usize = 100 * 1024 * 1024;
/// Matches upstream `MAX_PHYSICAL_SOCKET_BUFFERED_BYTES` (`64 * 1024 * 1024`):
/// OOM backstop for a socket whose client stopped draining.
pub(crate) const MAX_PHYSICAL_SOCKET_BUFFERED_BYTES: usize = 64 * 1024 * 1024;
const OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// Matches upstream `physicalSocketHasCapacity`: a physical frame fits when the
/// buffered bytes plus its size stay at or below the high-water mark.
pub(crate) fn physical_socket_has_capacity(
    buffered_bytes: usize,
    frame_bytes: usize,
    limit: usize,
) -> bool {
    buffered_bytes
        .checked_add(frame_bytes)
        .is_some_and(|total| total <= limit)
}

/// Frames are serialized by one writer task so socket writes never share a
/// `SplitSink`. Connection queues are limited by queued bytes like upstream
/// `FrameTransport`: admitting a frame past the limit fails the connection and
/// closes it, and later sends return `false`. Small count-bounded queues remain
/// for in-process test channels. Close frames ignore connection cancellation
/// (they are the shutdown path); once a close frame reaches the writer, the
/// writer emits it and exits, so no later application frame can overtake it on
/// the wire.
#[derive(Debug)]
pub(crate) enum OutboundFrame {
    ServerInfo(String, FrameTransportConfig),
    Text(String),
    Binary(Vec<u8>),
    /// Binary frame whose sender waits until the writer has written it to the
    /// socket and released its queue bytes (upstream `emitBinary` wait).
    BinaryWritten {
        bytes: Vec<u8>,
        written: tokio::sync::oneshot::Sender<()>,
    },
    Host {
        message: tokio_tungstenite::tungstenite::Message,
        written: tokio::sync::oneshot::Sender<()>,
    },
    RestartAck {
        text: String,
        reason: Option<String>,
    },
    ShutdownAck(String),
    Close {
        code: u16,
        reason: &'static str,
    },
}

fn encode_status_ack(payload: paseo_protocol::OtherStatusPayload) -> String {
    let message = WSOutboundMessage::Session {
        message: SessionOutboundMessage::OtherStatus {
            payload: Box::new(payload),
        },
    };
    encode_ws_outbound(&message).expect("acknowledgement serializes")
}

impl OutboundFrame {
    fn restart_ack(ack: RestartRequestedAck) -> Self {
        let reason = ack.reason.clone();
        Self::RestartAck {
            text: encode_status_ack(ack.into()),
            reason,
        }
    }

    fn shutdown_ack(ack: paseo_protocol::ShutdownRequestedAck) -> Self {
        Self::ShutdownAck(encode_status_ack(ack.into()))
    }

    /// Logical wire bytes counted against the connection's outbound queue.
    pub(crate) fn byte_len(&self) -> usize {
        match self {
            Self::ServerInfo(text, _) | Self::Text(text) => text.len(),
            Self::Binary(bytes) | Self::BinaryWritten { bytes, .. } => bytes.len(),
            Self::Host { message, .. } => message.len(),
            Self::RestartAck { text, .. } | Self::ShutdownAck(text) => text.len(),
            Self::Close { reason, .. } => 2 + reason.len(),
        }
    }
}

#[derive(Debug, Clone)]
enum OutboundQueue {
    Counted(mpsc::Sender<OutboundFrame>),
    ByteLimited {
        frames: mpsc::UnboundedSender<OutboundFrame>,
        state: Arc<OutboundQueueState>,
    },
}

/// Byte accounting shared between senders and the writer task of one connection.
#[derive(Debug)]
pub(crate) struct OutboundQueueState {
    queued_bytes: AtomicUsize,
    limit: usize,
    physical_limit: usize,
    failed: AtomicBool,
    abort: watch::Sender<bool>,
}

#[derive(Debug)]
enum ReserveFailure {
    Failed,
    LogicalLimit,
    PhysicalHighWater { buffered_bytes: usize },
}

impl OutboundQueueState {
    fn new(limit: usize, physical_limit: usize, abort: watch::Sender<bool>) -> Self {
        Self {
            queued_bytes: AtomicUsize::new(0),
            limit,
            physical_limit,
            failed: AtomicBool::new(false),
            abort,
        }
    }

    fn try_reserve(&self, bytes: usize) -> Result<(), ReserveFailure> {
        if self.is_failed() {
            return Err(ReserveFailure::Failed);
        }
        let mut current = self.queued_bytes.load(Ordering::Acquire);
        loop {
            if self.is_failed() {
                return Err(ReserveFailure::Failed);
            }
            // `current` covers both frames still waiting in the channel and the
            // frame the writer is currently writing (it is only released once the
            // socket write completes), matching upstream `socketBufferedAmount`.
            if !physical_socket_has_capacity(current, bytes, self.physical_limit) {
                return Err(ReserveFailure::PhysicalHighWater {
                    buffered_bytes: current,
                });
            }
            let Some(next) = current.checked_add(bytes) else {
                return Err(ReserveFailure::LogicalLimit);
            };
            if next > self.limit {
                return Err(ReserveFailure::LogicalLimit);
            }
            match self.queued_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self, bytes: usize) {
        self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn fail(&self) {
        if !self.failed.swap(true, Ordering::SeqCst) {
            let _ = self.abort.send_replace(true);
        }
    }
}

pub(crate) struct OutboundConnectionReceiver {
    frames: mpsc::UnboundedReceiver<OutboundFrame>,
    state: Arc<OutboundQueueState>,
}

impl OutboundConnectionReceiver {
    pub(crate) async fn recv(&mut self) -> Option<OutboundFrame> {
        self.frames.recv().await
    }

    pub(crate) fn abort_watch(&self) -> watch::Receiver<bool> {
        self.state.abort.subscribe()
    }

    pub(crate) fn release(&self, bytes: usize) {
        self.state.release(bytes);
    }
}

#[derive(Clone)]
pub(crate) struct OutboundSender {
    frames: OutboundQueue,
    cancellation: watch::Receiver<bool>,
    close_queued: Arc<AtomicBool>,
    // Host IDs are unique even when a legacy response ID is reused.
    owner: Option<(std::sync::Weak<SubscriptionRegistry>, String)>,
    hides_projectless: Arc<AtomicBool>,
    /// What the session may hear about. Set once it is admitted.
    scope: Arc<OnceLock<scope::Guard>>,
}

impl OutboundSender {
    /// Whether this client cannot show a workspace without a project.
    pub(crate) fn hides_projectless(&self) -> bool {
        self.hides_projectless.load(Ordering::Relaxed)
    }

    pub(crate) async fn send_server_info(
        &self,
        text: String,
        config: FrameTransportConfig,
    ) -> bool {
        self.send_frame(OutboundFrame::ServerInfo(text, config), false)
            .await
    }

    pub(crate) async fn send_session(&self, mut message: SessionOutboundMessage) -> bool {
        if *self.cancellation.borrow() {
            return false;
        }
        if self.hides_projectless() {
            crate::projectless::hide(&mut message);
        }
        let outbound = WSOutboundMessage::Session { message };
        let text = encode_ws_outbound(&outbound).expect("protocol outbound values serialize");
        self.send_text(text).await
    }

    pub(crate) async fn send_text(&self, mut text: String) -> bool {
        if let Some(guard) = self.scope.get().filter(|guard| guard.filters()) {
            match guard.outbound(text).await {
                Some(allowed) => text = allowed,
                // The connection is fine. The client just does not hear about it.
                None => return true,
            }
        }
        self.send_frame(OutboundFrame::Text(text), false).await
    }

    pub(crate) async fn send_binary(&self, bytes: Vec<u8>) -> bool {
        self.send_frame(OutboundFrame::Binary(bytes), false).await
    }

    /// Sends a binary frame and waits until the writer has finished writing it
    /// (and released its queue bytes), matching upstream `emitBinary`. Chunked
    /// producers such as file transfers use this for backpressure so a slow
    /// but reading client never fills the connection queue.
    pub(crate) async fn send_binary_and_wait(&self, bytes: Vec<u8>) -> bool {
        if matches!(self.frames, OutboundQueue::Counted(_)) {
            // In-process test channels have no writer to release a frame.
            return self.send_binary(bytes).await;
        }
        let (written, done) = tokio::sync::oneshot::channel();
        if !self
            .send_frame(OutboundFrame::BinaryWritten { bytes, written }, false)
            .await
        {
            return false;
        }
        // Writer failure or connection teardown drops the completion sender;
        // the cancellation watch covers a connection that closed first.
        let mut cancellation = self.cancellation.clone();
        tokio::select! {
            result = done => result.is_ok(),
            _ = cancellation.wait_for(|cancelled| *cancelled) => false,
        }
    }

    // Host link acknowledgements cover the socket write, including the writer queue.
    pub(crate) async fn send_host(&self, message: tokio_tungstenite::tungstenite::Message) -> bool {
        let (written, done) = tokio::sync::oneshot::channel();
        self.send_frame(OutboundFrame::Host { message, written }, false)
            .await
            && done.await.is_ok()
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

    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        match &self.frames {
            OutboundQueue::Counted(_) => 0,
            OutboundQueue::ByteLimited { state, .. } => state.queued_bytes.load(Ordering::Acquire),
        }
    }

    async fn send_frame(&self, frame: OutboundFrame, ignore_cancellation: bool) -> bool {
        if !ignore_cancellation && *self.cancellation.borrow() {
            return false;
        }
        let OutboundQueue::Counted(frames) = &self.frames else {
            // Byte-limited enqueue is synchronous: no capacity wait, and an
            // over-limit frame fails the connection instead of being dropped.
            let disconnected = self.cancellation.borrow();
            if !ignore_cancellation && *disconnected {
                return false;
            }
            return self.enqueue_byte_limited(frame);
        };
        let mut cancellation = self.cancellation.clone();
        let send = frames.reserve();
        let result = time::timeout(OUTBOUND_SEND_TIMEOUT, async {
            tokio::select! {
                result = send => result.ok(),
                _ = cancellation.wait_for(|cancelled| *cancelled), if !ignore_cancellation => None,
            }
        })
        .await;
        let Ok(Some(permit)) = result else {
            return false;
        };
        // Capacity and disconnect can become ready together. Keep the watch
        // read guard through enqueue so a detached reply cannot slip through.
        let disconnected = self.cancellation.borrow();
        if !ignore_cancellation && *disconnected {
            return false;
        }
        // Never hold the registry lock while waiting for capacity. Removal
        // and enqueue share this lock, so release cannot acknowledge first.
        if let Some((registry, id)) = &self.owner {
            let Some(registry) = registry.upgrade() else {
                return false;
            };
            let state = registry
                .state
                .lock()
                .expect("subscription registry mutex poisoned");
            if !state.releases.contains_key(id) {
                return false;
            }
            permit.send(frame);
        } else {
            permit.send(frame);
        }
        true
    }

    fn enqueue_byte_limited(&self, frame: OutboundFrame) -> bool {
        let OutboundQueue::ByteLimited { frames, state } = &self.frames else {
            unreachable!("byte-limited enqueue requires a byte-limited queue");
        };
        if state.is_failed() {
            return false;
        }
        let bytes = frame.byte_len();
        let send = |frame| {
            match state.try_reserve(bytes) {
                Ok(()) => {}
                Err(ReserveFailure::Failed) => return false,
                Err(ReserveFailure::LogicalLimit) => {
                    state.fail();
                    return false;
                }
                Err(ReserveFailure::PhysicalHighWater { buffered_bytes }) => {
                    tracing::warn!(
                        buffered_amount = buffered_bytes,
                        frame_bytes = bytes,
                        max_buffered_bytes = state.physical_limit,
                        "Closing physical WebSocket at outbound high-water mark"
                    );
                    state.fail();
                    return false;
                }
            }
            if frames.send(frame).is_err() {
                state.release(bytes);
                return false;
            }
            true
        };
        // Removal and enqueue share the registry lock, so release cannot
        // acknowledge a frame that is still being enqueued.
        if let Some((registry, id)) = &self.owner {
            let Some(registry) = registry.upgrade() else {
                return false;
            };
            let registry_state = registry
                .state
                .lock()
                .expect("subscription registry mutex poisoned");
            if !registry_state.releases.contains_key(id) {
                return false;
            }
            send(frame)
        } else {
            send(frame)
        }
    }
}

pub(crate) fn outbound_channel(
    capacity: usize,
    cancellation: watch::Receiver<bool>,
) -> (OutboundSender, mpsc::Receiver<OutboundFrame>) {
    let (frames, receiver) = mpsc::channel(capacity);
    (
        OutboundSender {
            frames: OutboundQueue::Counted(frames),
            cancellation,
            owner: None,
            hides_projectless: Arc::default(),
            scope: Arc::default(),
            close_queued: Arc::new(AtomicBool::new(false)),
        },
        receiver,
    )
}

/// Connection outbound queue matching upstream `FrameTransport`: unbounded
/// frame count with a byte limit on the in-flight and queued frames.
pub(crate) fn outbound_connection_channel(
    byte_limit: usize,
    cancellation: watch::Receiver<bool>,
) -> (OutboundSender, OutboundConnectionReceiver) {
    outbound_connection_channel_with_physical_limit(
        byte_limit,
        MAX_PHYSICAL_SOCKET_BUFFERED_BYTES,
        cancellation,
    )
}

pub(crate) fn outbound_connection_channel_with_physical_limit(
    byte_limit: usize,
    physical_limit: usize,
    cancellation: watch::Receiver<bool>,
) -> (OutboundSender, OutboundConnectionReceiver) {
    let (frames, receiver) = mpsc::unbounded_channel();
    let (abort, _) = watch::channel(false);
    let state = Arc::new(OutboundQueueState::new(byte_limit, physical_limit, abort));
    (
        OutboundSender {
            frames: OutboundQueue::ByteLimited {
                frames,
                state: Arc::clone(&state),
            },
            cancellation,
            owner: None,
            hides_projectless: Arc::default(),
            scope: Arc::default(),
            close_queued: Arc::new(AtomicBool::new(false)),
        },
        OutboundConnectionReceiver {
            frames: receiver,
            state,
        },
    )
}

pub(crate) type SubscriptionReleaseFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub(crate) type SubscriptionReleaseHandle =
    Box<dyn FnOnce() -> SubscriptionReleaseFuture + Send + 'static>;

/// Upstream `SessionDelivery.begin` rejection for a modern source whose request
/// carries no request id (`owned-subscriptions/index.ts`).
pub(crate) const OWNED_SUBSCRIPTION_REQUIRES_REQUEST_ID: &str =
    "Owned subscriptions require a requestId";
/// Upstream `SessionDelivery.begin` rejection for a modern source that chose its
/// own subscription id (`owned-subscriptions/index.ts`).
pub(crate) const SUBSCRIPTION_IDS_ARE_HOST_ASSIGNED: &str =
    "Subscription IDs are assigned by the host";

/// Identity of one subscription owned by a session source.
///
/// `id` is always host-assigned. `response_id` is the id the client sees in the
/// response and in every update; it equals `id` for modern sources, while
/// legacy sources keep the id they requested (upstream `responseId`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedSubscriptionIds {
    pub(crate) id: String,
    pub(crate) response_id: String,
}

/// Upstream family of the subscriptions to plugins.
pub(crate) const PLUGIN_RPC: &str = "plugin-rpc";

struct SubscriptionEntry {
    family: String,
    response_id: String,
    release: SubscriptionReleaseHandle,
    needs: Option<Needs>,
}

#[derive(Default)]
pub(crate) struct SubscriptionRegistry {
    state: Mutex<SubscriptionState>,
}

#[derive(Default)]
struct SubscriptionState {
    releases: HashMap<String, SubscriptionEntry>,
    // Keep the watermark even after release: an older dispatch can still arrive.
    latest: HashMap<String, u64>,
}

impl SubscriptionRegistry {
    /// Registers a subscription under its host-assigned id. For a legacy source
    /// every earlier subscription of the same family (upstream legacy slot) is
    /// unregistered and returned so the caller can release it.
    fn register(
        &self,
        family: &str,
        ids: OwnedSubscriptionIds,
        release: SubscriptionReleaseHandle,
        legacy: bool,
        receipt: u64,
        publish: impl FnOnce(),
    ) -> Vec<SubscriptionReleaseHandle> {
        let mut state = self
            .state
            .lock()
            .expect("subscription registry mutex poisoned");
        let SubscriptionState { releases, latest } = &mut *state;
        let mut displaced = Vec::new();
        if legacy {
            let watermark = latest.entry(family.to_owned()).or_default();
            if receipt < *watermark {
                return vec![release];
            }
            *watermark = receipt;
            let same_slot: Vec<String> = releases
                .iter()
                .filter(|(_, entry)| entry.family == family)
                .map(|(id, _)| id.clone())
                .collect();
            for id in same_slot {
                if let Some(entry) = releases.remove(&id) {
                    displaced.push(entry.release);
                }
            }
        }
        if let Some(previous) = releases.insert(
            ids.id,
            SubscriptionEntry {
                family: family.to_owned(),
                response_id: ids.response_id,
                release,
                needs: None,
            },
        ) {
            displaced.push(previous.release);
        }
        // Publish only accepted owners, before a concurrent release can remove them.
        publish();
        displaced
    }

    /// Upstream `SessionDelivery.release`: the host-assigned id, or for legacy
    /// sources also the id the client requested.
    fn take(&self, subscription_id: &str, legacy: bool) -> Option<SubscriptionReleaseHandle> {
        let mut state = self
            .state
            .lock()
            .expect("subscription registry mutex poisoned");
        let releases = &mut state.releases;
        if let Some(entry) = releases.remove(subscription_id) {
            return Some(entry.release);
        }
        if !legacy {
            return None;
        }
        let id = releases
            .iter()
            .find(|(_, entry)| entry.response_id == subscription_id)
            .map(|(id, _)| id.clone())?;
        releases.remove(&id).map(|entry| entry.release)
    }

    /// Upstream `SessionDelivery.releaseLegacySlot`: the subscription a legacy source holds
    /// in `family`.
    fn take_family(&self, family: &str) -> Option<SubscriptionReleaseHandle> {
        let mut state = self
            .state
            .lock()
            .expect("subscription registry mutex poisoned");
        let releases = &mut state.releases;
        let id = releases
            .iter()
            .find(|(_, entry)| entry.family == family)
            .map(|(id, _)| id.clone())?;
        releases.remove(&id).map(|entry| entry.release)
    }
}

/// Hello capabilities that shape delivery to a source (upstream `CLIENT_CAPS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeliveryCapabilities {
    pub(crate) plugin_binary_payloads: bool,
    pub(crate) background_agents: bool,
    pub(crate) agent_active_turn_behaviors: bool,
    pub(crate) selective_agent_timeline: bool,
    pub(crate) explicit_event_subscriptions: bool,
    pub(crate) compact_provider_snapshots: bool,
    pub(crate) provider_snapshot_references: bool,
    pub(crate) custom_mode_icons: bool,
    pub(crate) project_updates: bool,
    pub(crate) timeline_rewind_operations: bool,
    pub(crate) reasoning_merge_enum: bool,
    pub(crate) timeline_notifications: bool,
    pub(crate) plugin_timeline_items: bool,
    pub(crate) timeline_provider_switches: bool,
    pub(crate) terminal_chunked_replay: bool,
    pub(crate) workspace_waiting_status: bool,
    pub(crate) workspace_archive_warnings: bool,
    pub(crate) projectless_workspaces: bool,
}

impl DeliveryCapabilities {
    /// Older clients reject a workspace whose status is "waiting" and drop it; they showed this
    /// state as "running" before it had its own value (upstream `workspaceStatusForClient`).
    pub(crate) fn adapt_workspace(&self, workspace: &mut paseo_protocol::WorkspaceDescriptor) {
        use paseo_protocol::WorkspaceStatus;
        if !self.workspace_waiting_status && workspace.status == WorkspaceStatus::Waiting {
            workspace.status = WorkspaceStatus::Running;
        }
    }

    pub(crate) fn supports_timeline_item(&self, kind: &str) -> bool {
        match kind {
            "notification" => self.timeline_notifications,
            "plugin" => self.plugin_timeline_items,
            "provider_switch" => self.timeline_provider_switches,
            _ => true,
        }
    }
}

/// One `agent.timeline.set_subscription` owned by a source.
struct TimelineSubscriptionEntry {
    id: String,
    response_id: String,
    agent_ids: BTreeSet<String>,
}

/// One `session.events.set_subscription` owned by a source.
struct EventSubscriptionEntry {
    notifications: bool,
    id: String,
    response_id: String,
    events: HashSet<SessionEventSubscription>,
}

/// The timeline and event subscriptions a source owns, in creation order
/// (upstream `timelineSubscriptions` / `eventSubscriptions` maps).
#[derive(Default)]
struct OwnedStreams {
    heartbeat: Option<paseo_protocol::ClientHeartbeatPayload>,
    push_token: Option<String>,
    timelines: Vec<TimelineSubscriptionEntry>,
    events: Vec<EventSubscriptionEntry>,
}

#[derive(Clone)]
pub(crate) struct SessionContext {
    pub(crate) hosts: Arc<crate::services::connected_hosts::HostSession>,
    receipt: u64,
    pub(crate) local_endpoint: Option<std::net::SocketAddr>,
    pub(crate) peer: crate::services::clients::Peer,
    /// The client runs on this computer.
    pub(crate) local_client: bool,
    connection_id: u64,
    outbound: OutboundSender,
    subscriptions: Arc<SubscriptionRegistry>,
    disconnect: watch::Receiver<bool>,
    pub(crate) plugin_id: Option<paseo_protocol::PluginId>,
    client_id: Arc<OnceLock<String>>,
    auth_method: Arc<OnceLock<crate::services::password::AuthMethod>>,
    /// Whom the session acts for, in the accounts of the daemon.
    principal: Arc<OnceLock<(Principal, Arc<Access>)>>,
    grant: Arc<OnceLock<Arc<Grant>>>,
    /// What plugins allow the session. Another connection of the session can narrow it.
    session_limits: Arc<OnceLock<watch::Receiver<Limits>>>,
    /// Set from the hello `owned_subscriptions` capability (upstream
    /// `SessionDelivery.attach(source, modern)`).
    owned_subscriptions: Arc<OnceLock<bool>>,
    delivery_capabilities: Arc<OnceLock<DeliveryCapabilities>>,
    owned_streams: Arc<Mutex<OwnedStreams>>,
    terminal_streams: Arc<Mutex<crate::services::terminal::TerminalStreams>>,
    diff_slots: crate::services::git::DiffSlots,
}

impl SessionContext {
    pub(crate) fn new(
        connection_id: u64,
        outbound: OutboundSender,
        disconnect: watch::Receiver<bool>,
    ) -> Self {
        Self {
            hosts: Arc::default(),
            receipt: 0,
            local_endpoint: None,
            peer: Default::default(),
            local_client: false,
            connection_id,
            outbound,
            subscriptions: Arc::new(SubscriptionRegistry::default()),
            disconnect,
            plugin_id: None,
            client_id: Arc::new(OnceLock::new()),
            auth_method: Arc::new(OnceLock::new()),
            principal: Arc::default(),
            grant: Arc::default(),
            session_limits: Arc::default(),
            owned_subscriptions: Arc::new(OnceLock::new()),
            delivery_capabilities: Arc::new(OnceLock::new()),
            owned_streams: Arc::new(Mutex::new(OwnedStreams::default())),
            terminal_streams: Arc::default(),
            diff_slots: Default::default(),
        }
    }

    /// This connection's terminal stream slots.
    pub(crate) fn terminal_streams(
        &self,
    ) -> &Arc<Mutex<crate::services::terminal::TerminalStreams>> {
        &self.terminal_streams
    }

    /// This connection's diff revision slots.
    pub(crate) fn diff_slots(&self) -> &crate::services::git::DiffSlots {
        &self.diff_slots
    }

    pub(crate) fn set_auth_method(&self, method: crate::services::password::AuthMethod) {
        let _ = self.auth_method.set(method);
    }

    pub(crate) fn set_principal(&self, principal: Principal, access: Arc<Access>) {
        let _ = self.principal.set((principal, access));
    }

    /// From now on this session is as good as `other`: the same person, within the same limits.
    pub(crate) fn act_for(&self, other: &Self) {
        if let Some(method) = other.known_auth_method() {
            self.set_auth_method(method);
        }
        if let Some((principal, access)) = other.principal.get() {
            self.set_principal(principal.clone(), Arc::clone(access));
        }
        if let Some(grant) = other.grant() {
            self.set_grant(Arc::clone(grant));
        }
        if let Some(limits) = other.session_limits() {
            self.set_session_limits(limits.clone());
        }
    }

    pub(crate) fn principal(&self) -> Principal {
        self.principal.get().map_or_else(
            || Principal::owner(None),
            |(principal, _)| principal.clone(),
        )
    }

    /// As it looks now. `None` once the account is revoked.
    pub(crate) fn account(&self) -> Option<crate::services::access::Account> {
        let (principal, access) = self.principal.get()?;
        access.account(&principal.account_id)
    }

    /// The entry of `server_info` for it.
    pub(crate) fn current_account(&self) -> Option<(String, serde_json::Value)> {
        let account = self.account()?;
        let shown = serde_json::json!({
            "id": account.id,
            "label": account.label,
            "avatarRevision": account.avatar_revision,
        });
        Some(("currentAccount".to_owned(), shown))
    }

    pub(crate) fn credential_id(&self) -> Option<String> {
        let (principal, access) = self.principal.get()?;
        let device = principal.device.as_ref()?;
        access.credential(&principal.account_id, &device.public_key_b64)
    }

    pub(crate) fn auth_method(&self) -> crate::services::password::AuthMethod {
        *self.auth_method.get().expect("admission precedes dispatch")
    }

    pub(crate) fn known_auth_method(&self) -> Option<crate::services::password::AuthMethod> {
        self.auth_method.get().copied()
    }

    pub(crate) fn known_client_id(&self) -> Option<&str> {
        self.client_id.get().map(String::as_str)
    }

    /// Empty until the session is admitted.
    pub(crate) fn permissions(&self) -> Vec<DaemonPermission> {
        self.effective_permissions().unwrap_or_default()
    }

    fn holds(&self, permission: &DaemonPermission) -> bool {
        self.grant().is_some_and(|grant| grant.holds(permission))
            && self
                .session_limits
                .get()
                .is_none_or(|limits| limits.borrow().allows(permission))
    }

    /// Holds the session to its scope and its permissions from now on.
    pub(crate) fn guard_scope(&self, services: &Arc<DaemonServices>) {
        if let Some(limits) = self.session_limits() {
            let guard = scope::Guard::new(services, limits.clone(), self.permissions());
            let _ = self.outbound.scope.set(guard);
        }
    }

    pub(crate) fn scope(&self) -> Option<&scope::Guard> {
        self.outbound.scope.get()
    }

    pub(crate) fn set_session_limits(&self, limits: watch::Receiver<Limits>) {
        let _ = self.session_limits.set(limits);
    }

    pub(crate) fn session_limits(&self) -> Option<&watch::Receiver<Limits>> {
        self.session_limits.get()
    }

    pub(crate) fn set_client_id(&self, client_id: String) {
        let _ = self.client_id.set(client_id);
    }

    pub(crate) fn host_identity(&self) -> (&str, Vec<DaemonPermission>) {
        (
            self.client_id.get().expect("hello received"),
            self.effective_permissions().expect("hello received"),
        )
    }

    pub(crate) fn for_request(&self, receipt: u64) -> Self {
        Self {
            receipt,
            ..self.clone()
        }
    }

    pub(crate) fn subscription_outbound(&self, id: &str) -> OutboundSender {
        let mut outbound = self.outbound();
        outbound.owner = Some((Arc::downgrade(&self.subscriptions), id.to_owned()));
        outbound
    }

    /// Records the hello capabilities that shape delivery for this source.
    pub(crate) fn set_delivery_capabilities(&self, capabilities: DeliveryCapabilities) {
        self.outbound
            .hides_projectless
            .store(!capabilities.projectless_workspaces, Ordering::Relaxed);
        let _ = self.delivery_capabilities.set(capabilities);
    }

    /// Whether this client cannot show a workspace without a project.
    pub(crate) fn hides_projectless(&self) -> bool {
        self.outbound.hides_projectless()
    }

    pub(crate) fn supports_background_agents(&self) -> bool {
        self.delivery_capabilities().background_agents
    }

    pub(crate) fn supports_plugin_binary_payloads(&self) -> bool {
        self.delivery_capabilities().plugin_binary_payloads
    }

    pub(crate) fn supports_agent_active_turn_behaviors(&self) -> bool {
        self.delivery_capabilities().agent_active_turn_behaviors
    }

    pub(crate) fn archive_checks(&self) -> ArchiveChecks {
        if self.delivery_capabilities().workspace_archive_warnings {
            ArchiveChecks::All
        } else {
            ArchiveChecks::Plugins
        }
    }

    pub(crate) fn delivery_capabilities(&self) -> DeliveryCapabilities {
        self.delivery_capabilities
            .get()
            .copied()
            .unwrap_or_default()
    }

    /// Upstream implicit timeline delivery (`forwardAgentStream`): only legacy
    /// sources without `selective_agent_timeline` receive agent streams they
    /// did not subscribe to.
    pub(crate) fn receives_implicit_agent_streams(&self) -> bool {
        !self.owned_subscriptions() && !self.delivery_capabilities().selective_agent_timeline
    }

    /// Upstream `legacyWantsEvent` for the agent permission/attention events:
    /// only legacy sources without `explicit_event_subscriptions` receive them
    /// without an event subscription.
    pub(crate) fn receives_implicit_agent_events(&self) -> bool {
        !self.owned_subscriptions() && !self.delivery_capabilities().explicit_event_subscriptions
    }

    pub(crate) fn receives_implicit_provider_updates(&self) -> bool {
        !self.owned_subscriptions() && !self.delivery_capabilities().explicit_event_subscriptions
    }

    pub(crate) fn receives_implicit_project_updates(&self) -> bool {
        let caps = self.delivery_capabilities();
        !self.owned_subscriptions() && caps.project_updates && !caps.explicit_event_subscriptions
    }

    /// Upstream legacyWantsEvent keeps checkout status implicit even when
    /// other events require explicit subscriptions.
    pub(crate) fn receives_implicit_checkout_updates(&self) -> bool {
        !self.owned_subscriptions() && self.has_any_permission(&[DaemonPermission::WorkspaceRead])
    }

    /// Upstream skips `attention_required` stream events for modern and
    /// `selective_agent_timeline` sources; they get `agent_attention_required`.
    pub(crate) fn receives_attention_stream_events(&self) -> bool {
        !self.owned_subscriptions() && !self.delivery_capabilities().selective_agent_timeline
    }

    /// Upstream `appliesRewinds`: timeline pages carry `retirements` only for
    /// sources with `timeline_rewind_operations`.
    pub(crate) fn applies_timeline_rewinds(&self) -> bool {
        self.delivery_capabilities().timeline_rewind_operations
    }

    pub(crate) fn supports_timeline_item(&self, kind: &str) -> bool {
        self.delivery_capabilities().supports_timeline_item(kind)
    }

    /// Upstream `CLIENT_CAPS.reasoningMergeEnum`: without it `reasoning_merge`
    /// is filtered out of timeline entries' `collapsed`.
    pub(crate) fn supports_reasoning_merge_enum(&self) -> bool {
        self.delivery_capabilities().reasoning_merge_enum
    }

    /// The `subscriptionId` an owned frame carries for this source: modern
    /// sources see the host id, legacy sources get untagged frames
    /// (upstream `tagForSource` / `legacyMessage`).
    pub(crate) fn owned_frame_tag(&self, response_id: &str) -> Option<String> {
        self.owned_subscriptions().then(|| response_id.to_owned())
    }

    pub(crate) fn add_timeline_subscription(
        &self,
        ids: &OwnedSubscriptionIds,
        agent_ids: BTreeSet<String>,
    ) {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .timelines
            .push(TimelineSubscriptionEntry {
                id: ids.id.clone(),
                response_id: ids.response_id.clone(),
                agent_ids,
            });
    }

    /// The release of a timeline subscription added with
    /// [`Self::add_timeline_subscription`]. It holds only the source's stream
    /// table, never the context (whose registry stores the release).
    pub(crate) fn timeline_subscription_release(&self, id: String) -> SubscriptionReleaseHandle {
        let streams = Arc::clone(&self.owned_streams);
        Box::new(move || -> SubscriptionReleaseFuture {
            Box::pin(async move {
                streams
                    .lock()
                    .expect("owned streams mutex poisoned")
                    .timelines
                    .retain(|entry| entry.id != id);
            })
        })
    }

    /// Guarded senders and response ids of this source's timeline subscriptions that contain
    /// `agent_id`, one per subscription.
    pub(crate) fn timeline_subscriptions_for(
        &self,
        agent_id: &str,
    ) -> Vec<(OutboundSender, String)> {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .timelines
            .iter()
            .filter(|entry| entry.agent_ids.contains(agent_id))
            .map(|entry| {
                (
                    self.subscription_outbound(&entry.id),
                    entry.response_id.clone(),
                )
            })
            .collect()
    }

    pub(crate) fn heartbeat(&self) -> Option<paseo_protocol::ClientHeartbeatPayload> {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .heartbeat
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_heartbeat_for_test(&self, heartbeat: paseo_protocol::ClientHeartbeatPayload) {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .heartbeat = Some(heartbeat);
    }

    pub(crate) fn attention_deliveries(
        &self,
        event: SessionEventSubscription,
    ) -> Vec<(OutboundSender, Option<String>, bool)> {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .events
            .iter()
            .filter(|entry| entry.events.contains(&event))
            .map(|entry| {
                (
                    self.subscription_outbound(&entry.id),
                    self.owned_frame_tag(&entry.response_id),
                    entry.notifications,
                )
            })
            .collect()
    }

    pub(crate) fn add_event_subscription(
        &self,
        ids: &OwnedSubscriptionIds,
        events: HashSet<SessionEventSubscription>,
        notifications: bool,
    ) {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .events
            .push(EventSubscriptionEntry {
                notifications,
                id: ids.id.clone(),
                response_id: ids.response_id.clone(),
                events,
            });
    }

    /// The release of an event subscription added with
    /// [`Self::add_event_subscription`].
    pub(crate) fn event_subscription_release(&self, id: String) -> SubscriptionReleaseHandle {
        let streams = Arc::clone(&self.owned_streams);
        Box::new(move || -> SubscriptionReleaseFuture {
            Box::pin(async move {
                streams
                    .lock()
                    .expect("owned streams mutex poisoned")
                    .events
                    .retain(|entry| entry.id != id);
            })
        })
    }

    /// Response ids of this source's event subscriptions selecting `event`,
    /// one per subscription.
    pub(crate) fn event_subscriptions_for(&self, event: SessionEventSubscription) -> Vec<String> {
        self.event_deliveries(event)
            .into_iter()
            .map(|(_, id)| id)
            .collect()
    }

    pub(crate) fn event_deliveries(
        &self,
        event: SessionEventSubscription,
    ) -> Vec<(OutboundSender, String)> {
        self.owned_streams
            .lock()
            .expect("owned streams mutex poisoned")
            .events
            .iter()
            .filter(|entry| entry.events.contains(&event))
            .map(|entry| {
                (
                    self.subscription_outbound(&entry.id),
                    entry.response_id.clone(),
                )
            })
            .collect()
    }

    pub(crate) fn effective_permissions(&self) -> Option<Vec<DaemonPermission>> {
        let mut permissions = self.grant()?.permissions();
        permissions.retain(|permission| self.holds(permission));
        Some(permissions)
    }

    pub(crate) fn set_effective_permissions(&self, permissions: Vec<DaemonPermission>) {
        self.set_grant(Arc::new(Grant::new(permissions.clone(), permissions)));
    }

    pub(crate) fn set_grant(&self, grant: Arc<Grant>) {
        let _ = self.grant.set(grant);
    }

    /// `None` until the session is admitted.
    pub(crate) fn grant(&self) -> Option<&Arc<Grant>> {
        self.grant.get()
    }

    /// Records whether the hello advertised the `owned_subscriptions`
    /// capability; ownership cannot be renegotiated on an active source.
    pub(crate) fn set_owned_subscriptions(&self, modern: bool) {
        let _ = self.owned_subscriptions.set(modern);
    }

    /// Whether this source uses host-owned subscriptions (a "modern" source).
    pub(crate) fn owned_subscriptions(&self) -> bool {
        self.owned_subscriptions.get().copied().unwrap_or(false)
    }

    /// Upstream `SessionDelivery.begin` id assignment. A modern source must send a
    /// request id and must not choose a subscription id; a legacy source keeps a
    /// non-blank requested id as its response id.
    pub(crate) fn begin_subscription(
        &self,
        request_id: &str,
        requested_id: Option<&str>,
    ) -> Result<OwnedSubscriptionIds, &'static str> {
        let modern = self.owned_subscriptions();
        if modern && request_id.is_empty() {
            return Err(OWNED_SUBSCRIPTION_REQUIRES_REQUEST_ID);
        }
        if modern && requested_id.is_some() {
            return Err(SUBSCRIPTION_IDS_ARE_HOST_ASSIGNED);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let response_id = match requested_id.map(str::trim) {
            Some(requested) if !modern && !requested.is_empty() => requested.to_owned(),
            _ => id.clone(),
        };
        Ok(OwnedSubscriptionIds { id, response_id })
    }

    /// Whether this source holds at least one of `required` (upstream
    /// `requiredPermissionForOutbound` checks before an event is emitted).
    pub(crate) fn has_any_permission(&self, required: &[DaemonPermission]) -> bool {
        required.iter().any(|permission| self.holds(permission))
    }

    pub(crate) fn allows_inbound(&self, message: &SessionInboundMessage) -> bool {
        if self.grant().is_none() {
            return false;
        }
        match required_permission_for_inbound(message) {
            InboundPermissionRequirement::None => true,
            InboundPermissionRequirement::All(required) => {
                required.iter().all(|permission| self.holds(permission))
            }
            InboundPermissionRequirement::Any(required) => self.has_any_permission(required),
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

    /// Only for requester-owned waits. Mutations must already be handed off
    /// before their caller can abandon the result.
    pub(crate) async fn until_disconnect<F: Future>(&self, wait: F) -> Option<F::Output> {
        let mut disconnect = self.disconnect_watch();
        tokio::select! {
            biased;
            _ = disconnect.wait_for(|closed| *closed) => None,
            result = wait => Some(result),
        }
    }

    /// Registers a begun subscription and returns the releases of the
    /// subscriptions it displaced (the same id, or a legacy source's earlier
    /// subscription of the same family); callers run them.
    pub(crate) fn register_subscription(
        &self,
        family: &str,
        ids: OwnedSubscriptionIds,
        release: SubscriptionReleaseHandle,
    ) -> Vec<SubscriptionReleaseHandle> {
        self.register_subscription_with_publish(family, ids, release, || {})
    }

    /// Publication runs synchronously under the registry lock. Only touch the stream table.
    pub(crate) fn register_subscription_with_publish(
        &self,
        family: &str,
        ids: OwnedSubscriptionIds,
        release: SubscriptionReleaseHandle,
        publish: impl FnOnce(),
    ) -> Vec<SubscriptionReleaseHandle> {
        // A detached browser registration must publish before teardown takes
        // its host snapshot, or release without ever replacing a live host.
        let disconnected = self.disconnect.borrow();
        if family == BROWSER_HOST && *disconnected {
            return vec![release];
        }
        self.subscriptions.register(
            family,
            ids,
            release,
            // Channels always have independent server-assigned IDs, even for legacy clients.
            !self.owned_subscriptions() && !matches!(family, "host-link" | "host-route"),
            self.receipt,
            publish,
        )
    }

    /// The subscription ends once the session lacks what it needs. For those whose frames nobody
    /// looks at before they go out.
    pub(crate) fn hold_subscription_to(&self, id: &str, needs: Needs) {
        let mut state = self
            .subscriptions
            .state
            .lock()
            .expect("subscription registry mutex poisoned");
        if let Some(entry) = state.releases.get_mut(id) {
            entry.needs = Some(needs);
        }
    }

    /// Ends the subscriptions the session may not have anymore.
    pub(crate) async fn release_disallowed(&self) {
        let held: Vec<_> = {
            let state = self
                .subscriptions
                .state
                .lock()
                .expect("subscription registry mutex poisoned");
            let entries = state.releases.iter();
            entries
                .filter_map(|(id, entry)| Some((id.clone(), entry.needs.clone()?)))
                .collect()
        };
        for (id, needs) in held {
            let in_scope = match (needs.place, self.scope()) {
                (Some(place), Some(guard)) => guard.reaches(place).await,
                _ => true,
            };
            let allowed =
                needs.permissions.is_empty() || self.has_any_permission(&needs.permissions);
            if in_scope && allowed {
                continue;
            }
            let entry = {
                let state = self.subscriptions.state.lock();
                let mut state = state.expect("subscription registry mutex poisoned");
                state.releases.remove(&id)
            };
            let Some(entry) = entry else { continue };
            (entry.release)().await;
            if entry.family == PLUGIN_RPC {
                let error = "Session is no longer authorized for this plugin subscription";
                self.send_session(SessionOutboundMessage::PluginRpcClosed {
                    payload: Box::new(paseo_protocol::PluginRpcClosedPayload {
                        subscription_id: entry.response_id,
                        error: Some(error.to_owned()),
                    }),
                })
                .await;
            }
        }
    }

    pub(crate) fn take_subscription_release(
        &self,
        subscription_id: &str,
    ) -> Option<SubscriptionReleaseHandle> {
        self.subscriptions
            .take(subscription_id, !self.owned_subscriptions())
    }

    pub(crate) fn take_family_release(&self, family: &str) -> Option<SubscriptionReleaseHandle> {
        self.subscriptions.take_family(family)
    }

    pub(crate) fn browser_host_ids(&self) -> Vec<String> {
        self.subscriptions
            .state
            .lock()
            .expect("subscription registry mutex poisoned")
            .releases
            .iter()
            .filter(|(_, entry)| entry.family == BROWSER_HOST)
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) async fn release_browser_hosts(&self) {
        for id in self.browser_host_ids() {
            if let Some(release) = self.take_subscription_release(&id) {
                release().await;
            }
        }
    }

    async fn release_subscription(&self, request_id: String, subscription_id: String) {
        if let Some(release) = self.take_subscription_release(&subscription_id) {
            release().await;
        }
        self.send_session(SessionOutboundMessage::SubscriptionReleaseResponse {
            payload: Box::new(SubscriptionReleaseResponsePayload {
                request_id,
                subscription_id,
            }),
        })
        .await;
    }

    /// Upstream session dispatch failure: a handler that throws answers its
    /// request with `Request failed: <message>` (`handler_error`) and logs an
    /// activity error.
    pub(crate) async fn send_handler_error(
        &self,
        request_id: impl Into<String>,
        request_type: &str,
        message: &str,
    ) {
        self.send_rpc_error(
            request_id,
            Some(request_type.to_owned()),
            format!("Request failed: {message}"),
            Some("handler_error".to_owned()),
        )
        .await;
        self.send_activity_log_error(format!("Error: {message}"))
            .await;
    }

    pub(crate) async fn send_session(&self, message: SessionOutboundMessage) -> bool {
        self.outbound.send_session(message).await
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

    /// Upstream `emit(activity_log)`: `activity_log` is a session event, so a
    /// modern source receives it only through its event subscriptions that
    /// select it (one tagged copy each); a legacy source receives it once.
    pub(crate) async fn send_activity_log_error(&self, content: impl Into<String>) -> bool {
        let content: String = content.into();
        let id = UuidString::new(uuid::Uuid::new_v4().to_string())
            .expect("generated activity ids are UUIDs");
        let timestamp = IsoDateTimeString::new(iso8601_utc_now())
            .expect("generated activity timestamps are ISO datetimes");
        let mut payload = serde_json::json!({
            "id": id,
            "timestamp": timestamp,
            "type": "error",
            "content": content,
        });
        let tags: Vec<_> = if self.owned_subscriptions() {
            self.event_deliveries(SessionEventSubscription::ActivityLog)
                .into_iter()
                .map(|(sender, id)| (sender, Some(id)))
                .collect()
        } else {
            vec![(self.outbound(), None)]
        };
        let mut sent = true;
        for (sender, tag) in tags {
            if let (Some(subscription_id), Some(fields)) = (tag, payload.as_object_mut()) {
                fields.insert(
                    "subscriptionId".to_owned(),
                    serde_json::Value::String(subscription_id),
                );
            }
            let response = serde_json::json!({
                "type": "session",
                "message": {
                    "type": "activity_log",
                    "payload": payload,
                },
            });
            sent &= sender.send_text(response.to_string()).await;
        }
        sent
    }
}

const DAEMON_READ_PERMISSION: &[DaemonPermission] = &[DaemonPermission::DaemonRead];
/// Any but `hub.execute`, which the hub holds rather than an account.
pub(crate) const ACCOUNT_PERMISSIONS: &[DaemonPermission] = &[
    DaemonPermission::DaemonRead,
    DaemonPermission::DaemonManage,
    DaemonPermission::TunnelManage,
    DaemonPermission::AccessManage,
    DaemonPermission::WorkspaceRead,
    DaemonPermission::WorkspaceWrite,
    DaemonPermission::WorkspaceManage,
    DaemonPermission::AutomationManage,
];
const DAEMON_MANAGE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::DaemonManage];
const WORKSPACE_MANAGE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::WorkspaceManage];
const WORKSPACE_WRITE_PERMISSION: &[DaemonPermission] = &[DaemonPermission::WorkspaceWrite];
const WORKSPACE_READ_PERMISSION: &[DaemonPermission] = &[DaemonPermission::WorkspaceRead];
const WORKSPACE_READ_OR_DAEMON_READ_OR_HUB_EXECUTE: &[DaemonPermission] = &[
    DaemonPermission::WorkspaceRead,
    DaemonPermission::DaemonRead,
    DaemonPermission::HubExecute,
];
pub(crate) const WORKSPACE_READ_OR_HUB_EXECUTE: &[DaemonPermission] = &[
    DaemonPermission::WorkspaceRead,
    DaemonPermission::HubExecute,
];
pub(crate) const DAEMON_READ_OR_HUB_EXECUTE: &[DaemonPermission] =
    &[DaemonPermission::DaemonRead, DaemonPermission::HubExecute];
const WORKSPACE_WRITE_OR_HUB_EXECUTE: &[DaemonPermission] = &[
    DaemonPermission::WorkspaceWrite,
    DaemonPermission::HubExecute,
];

enum InboundPermissionRequirement {
    None,
    All(&'static [DaemonPermission]),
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
        | SessionInboundMessage::AgentQueueWithdraw(_)
        | SessionInboundMessage::AgentQueuePromote(_)
        | SessionInboundMessage::StopBackgroundWork { .. }
        | SessionInboundMessage::ArchiveAgent { .. }
        | SessionInboundMessage::CancelAgent { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::BrowserHostRegisterRequest(_)
        | SessionInboundMessage::BrowserAutomationExecuteResponse { .. }
        | SessionInboundMessage::AgentTimelineAppend(_)
        | SessionInboundMessage::ImportAgent(_)
        | SessionInboundMessage::AgentProviderSwitch(_)
        | SessionInboundMessage::AgentRewind { .. }
        | SessionInboundMessage::ClearAgentAttention { .. }
        | SessionInboundMessage::DeleteAgent { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::FetchRecentProviderSessions(_)
        | SessionInboundMessage::ClientHeartbeat(_)
        | SessionInboundMessage::RegisterPushToken { .. }
        | SessionInboundMessage::PushUnregister { .. }
        | SessionInboundMessage::FetchAgentHistory(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_PERMISSION)
        }
        SessionInboundMessage::FetchAgents(_)
        | SessionInboundMessage::FetchAgent { .. }
        | SessionInboundMessage::FetchWorkspace(_)
        | SessionInboundMessage::FetchWorkspaces(_)
        | SessionInboundMessage::AgentTimelineSetSubscription(_)
        | SessionInboundMessage::FetchAgentTimeline(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::SessionEventsSetSubscription(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_OR_DAEMON_READ_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::AgentQueueSync(_)
        | SessionInboundMessage::AgentForkContext { .. }
        | SessionInboundMessage::AgentTimelineSearch(_)
        | SessionInboundMessage::AgentTimelineListPrompts(_)
        | SessionInboundMessage::ListProviderSubagents { .. }
        | SessionInboundMessage::FetchProviderSubagentTimeline { .. }
        | SessionInboundMessage::ListBackgroundWork { .. }
        | SessionInboundMessage::WorkspaceLabelList { .. }
        | SessionInboundMessage::WaitForFinish(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_PERMISSION)
        }
        SessionInboundMessage::WorkspaceClearAttention { .. }
        | SessionInboundMessage::DetachAgent { .. }
        | SessionInboundMessage::UpdateAgent { .. }
        | SessionInboundMessage::AgentMetadataUpdate(_)
        | SessionInboundMessage::WorkspaceMarkUnread { .. }
        | SessionInboundMessage::ResumeAgent(_)
        | SessionInboundMessage::RefreshAgent(_)
        | SessionInboundMessage::AgentPermissionResponse { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::OpenProject(_)
        | SessionInboundMessage::ProjectAdd(_)
        | SessionInboundMessage::ProjectCreateDirectory(_)
        | SessionInboundMessage::ProjectGithubClone(_)
        | SessionInboundMessage::CreatePaseoWorktree(_)
        | SessionInboundMessage::PaseoWorktreeArchive(_)
        | SessionInboundMessage::WorkspaceCreate(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_MANAGE_PERMISSION)
        }
        SessionInboundMessage::HostsList(_) => {
            InboundPermissionRequirement::Any(DAEMON_READ_PERMISSION)
        }
        SessionInboundMessage::HostsAdd(_)
        | SessionInboundMessage::HostsUpdate(_)
        | SessionInboundMessage::HostsRemove(_)
        | SessionInboundMessage::TunnelExposureOpen(_)
        | SessionInboundMessage::TunnelExposureClose(_)
        | SessionInboundMessage::WorkspaceScriptTunnelOpen(_)
        | SessionInboundMessage::WorkspaceScriptTunnelClose(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::TunnelManage])
        }
        SessionInboundMessage::HostsRouteOpen(_)
        | SessionInboundMessage::HostsLinkOpen(_)
        | SessionInboundMessage::HostsRouteFrame(_)
        | SessionInboundMessage::HostsRouteClose(_)
        | SessionInboundMessage::HostsLinkAck(_) => InboundPermissionRequirement::None,
        SessionInboundMessage::TunnelProvidersList(_)
        | SessionInboundMessage::McpServerGetStatus(_)
        | SessionInboundMessage::TunnelExposuresList(_) => InboundPermissionRequirement::Any(&[
            DaemonPermission::DaemonRead,
            DaemonPermission::TunnelManage,
        ]),
        SessionInboundMessage::McpServerConfigure(_) => InboundPermissionRequirement::Any(&[
            DaemonPermission::TunnelManage,
            DaemonPermission::AccessManage,
        ]),
        SessionInboundMessage::McpServerAccessList(_)
        | SessionInboundMessage::McpServerTokensCreate(_)
        | SessionInboundMessage::McpServerCredentialsRevoke(_)
        | SessionInboundMessage::McpServerApprovalsDecide(_)
        | SessionInboundMessage::McpServerApprovalCodesCreate(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::AccessManage])
        }
        SessionInboundMessage::NetworkTunnelCreateTicket(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::DaemonTailscaleSet(_)
        | SessionInboundMessage::SetDaemonConfig(_)
        | SessionInboundMessage::DaemonConfigReload(_)
        | SessionInboundMessage::ShutdownServer(_)
        | SessionInboundMessage::RestartServer { .. }
        | SessionInboundMessage::DaemonUpdate { .. }
        | SessionInboundMessage::PluginRegistryList(_)
        | SessionInboundMessage::PluginRegistryGet(_)
        | SessionInboundMessage::PluginList(_)
        | SessionInboundMessage::PluginLogsGet(_)
        | SessionInboundMessage::PluginDirectoryInstall(_)
        | SessionInboundMessage::PluginDirectoryInspect(_)
        | SessionInboundMessage::PluginSourceInstall(_)
        | SessionInboundMessage::PluginSourceUpdatePreview(_)
        | SessionInboundMessage::PluginSourceUpdateApply(_)
        | SessionInboundMessage::PluginReload(_)
        | SessionInboundMessage::PluginEnable(_)
        | SessionInboundMessage::PluginSetRequired(_)
        | SessionInboundMessage::PluginDisable(_)
        | SessionInboundMessage::PluginRemove(_) => {
            InboundPermissionRequirement::Any(DAEMON_MANAGE_PERMISSION)
        }
        SessionInboundMessage::PluginCatalogGet(_) => InboundPermissionRequirement::Any(&[
            DaemonPermission::DaemonRead,
            DaemonPermission::DaemonManage,
        ]),
        // The plugin says what a call needs.
        SessionInboundMessage::PluginRpcInvoke(_)
        | SessionInboundMessage::PluginRpcSubscribe(_) => {
            InboundPermissionRequirement::Any(ACCOUNT_PERMISSIONS)
        }
        SessionInboundMessage::WorkspaceRecoveryRestore(_)
        | SessionInboundMessage::WorkspaceTitleSet { .. }
        | SessionInboundMessage::ArchiveWorkspace { .. }
        | SessionInboundMessage::WorkspaceArchiveInspect { .. }
        | SessionInboundMessage::WorkspaceArchiveUndo { .. } => {
            InboundPermissionRequirement::Any(&[
                DaemonPermission::WorkspaceManage,
                DaemonPermission::HubExecute,
            ])
        }
        SessionInboundMessage::WorkspaceMetadataUpdate(_)
        | SessionInboundMessage::WorkspaceLabelUpdate(_)
        | SessionInboundMessage::WorkspaceLabelDelete(_)
        | SessionInboundMessage::ProjectRename(_)
        | SessionInboundMessage::ProjectRemove(_)
        | SessionInboundMessage::ProjectIconSet(_)
        | SessionInboundMessage::WorkspaceLabelAssignmentSet { .. }
        | SessionInboundMessage::WorkspacePinSet { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_MANAGE_PERMISSION)
        }
        SessionInboundMessage::ProjectList { .. }
        | SessionInboundMessage::WorkspaceRecoveryInspect(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::Diagnostics { .. }
        | SessionInboundMessage::ProviderUsageList { .. }
        | SessionInboundMessage::UsageListReports(_)
        | SessionInboundMessage::AuthenticationListSources(_) => {
            InboundPermissionRequirement::Any(DAEMON_READ_PERMISSION)
        }
        SessionInboundMessage::AuthenticationStart(_)
        | SessionInboundMessage::AuthenticationObserveAttempt(_)
        | SessionInboundMessage::AuthenticationInput(_)
        | SessionInboundMessage::AuthenticationCancel(_)
        | SessionInboundMessage::AuthenticationDisconnect(_)
        | SessionInboundMessage::AuthenticationRevoke(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::DaemonManage])
        }
        SessionInboundMessage::ValidateBranch(_)
        | SessionInboundMessage::BranchSuggestions(_)
        | SessionInboundMessage::DirectorySuggestions(_)
        | SessionInboundMessage::ProjectSuggestions(_)
        | SessionInboundMessage::WorkspaceGithubSearchRepositories(_)
        | SessionInboundMessage::ReadProjectConfig(_)
        | SessionInboundMessage::WorkspaceSetupStatus(_)
        | SessionInboundMessage::WorkspaceSetupSubscribe(_)
        | SessionInboundMessage::WorkspaceScriptList(_)
        | SessionInboundMessage::ListTerminals(_)
        | SessionInboundMessage::SubscribeTerminals(_)
        | SessionInboundMessage::UnsubscribeTerminals(_)
        | SessionInboundMessage::SubscribeTerminal(_)
        | SessionInboundMessage::UnsubscribeTerminal(_)
        | SessionInboundMessage::CaptureTerminal(_)
        | SessionInboundMessage::PaseoWorktreeList(_)
        | SessionInboundMessage::WorkspaceArchiveList(_)
        | SessionInboundMessage::FsFileSubscribe(_)
        | SessionInboundMessage::FsFileUnsubscribe(_)
        | SessionInboundMessage::FileDownloadToken(_)
        | SessionInboundMessage::FileExplorer(_)
        | SessionInboundMessage::CreationSubscribe(_)
        | SessionInboundMessage::ProjectIconGet(_)
        | SessionInboundMessage::ProjectIcon(_)
        | SessionInboundMessage::WorkspaceLabelDeleteInspect(_)
        | SessionInboundMessage::CheckoutRefresh { .. }
        | SessionInboundMessage::CheckoutDiffGet(_)
        | SessionInboundMessage::SubscribeCheckoutDiffRequest(_)
        | SessionInboundMessage::UnsubscribeCheckoutDiffRequest(_)
        | SessionInboundMessage::DiffSubscribe(_)
        | SessionInboundMessage::DiffUnsubscribe(_)
        | SessionInboundMessage::StashList(_)
        | SessionInboundMessage::CheckoutStatus { .. }
        | SessionInboundMessage::CheckoutForgeGetCheckDetails(_)
        | SessionInboundMessage::PullRequestTimeline(_)
        | SessionInboundMessage::CheckoutGithubGetCheckDetails(_)
        | SessionInboundMessage::ForgeSearch(_)
        | SessionInboundMessage::GithubSearch(_)
        | SessionInboundMessage::CheckoutPrStatus { .. } => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_PERMISSION)
        }
        // Everyone sees and edits what is their own. The handlers check the rest.
        SessionInboundMessage::AccessStatusGet(_)
        | SessionInboundMessage::AccessAccountsList(_)
        | SessionInboundMessage::AccessAccountUpdate(_)
        | SessionInboundMessage::AccessAccountAvatarSet(_)
        | SessionInboundMessage::AccessAccountAvatarGet(_)
        | SessionInboundMessage::AccessCredentialRevoke(_) => {
            InboundPermissionRequirement::Any(ACCOUNT_PERMISSIONS)
        }
        SessionInboundMessage::HubConnect(_)
        | SessionInboundMessage::HubGetStatus(_)
        | SessionInboundMessage::HubDisconnect(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::TunnelManage])
        }
        SessionInboundMessage::HubExecutionAgentCreate(_)
        | SessionInboundMessage::HubExecutionAgentValidate(_)
        | SessionInboundMessage::HubExecutionControl(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::HubExecute])
        }
        SessionInboundMessage::DaemonGetPairingOffer(_)
        | SessionInboundMessage::HubPermissionsUpdate(_)
        | SessionInboundMessage::AccessPolicySet(_)
        | SessionInboundMessage::AccessAccountRevoke(_)
        | SessionInboundMessage::AccessAccountUpsertExternal(_)
        | SessionInboundMessage::AccessInvitationCreate(_)
        | SessionInboundMessage::AccessInvitationList(_)
        | SessionInboundMessage::AccessInvitationRevoke(_)
        | SessionInboundMessage::AccessSessionEvict(_)
        | SessionInboundMessage::AccessSessionSetScope(_)
        | SessionInboundMessage::DaemonClientsListRequest(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::AccessManage])
        }
        SessionInboundMessage::DaemonAuthPasswordSetRequest(_) => {
            InboundPermissionRequirement::All(&[
                DaemonPermission::DaemonManage,
                DaemonPermission::AccessManage,
            ])
        }
        SessionInboundMessage::ChatCreate(_)
        | SessionInboundMessage::ChatDelete(_)
        | SessionInboundMessage::ChatPost(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::ChatInspect(_)
        | SessionInboundMessage::ChatList(_)
        | SessionInboundMessage::ChatRead(_)
        | SessionInboundMessage::ChatWait(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_READ_PERMISSION)
        }
        SessionInboundMessage::LoopRun(_)
        | SessionInboundMessage::LoopList(_)
        | SessionInboundMessage::LoopInspect(_)
        | SessionInboundMessage::LoopLogs(_)
        | SessionInboundMessage::LoopStop(_)
        | SessionInboundMessage::ScheduleList(_)
        | SessionInboundMessage::ScheduleCreate(_)
        | SessionInboundMessage::ScheduleInspect(_)
        | SessionInboundMessage::ScheduleLogs(_)
        | SessionInboundMessage::SchedulePause(_)
        | SessionInboundMessage::ScheduleResume(_)
        | SessionInboundMessage::ScheduleDelete(_)
        | SessionInboundMessage::ScheduleRunOnce(_)
        | SessionInboundMessage::ScheduleUpdate(_) => {
            InboundPermissionRequirement::Any(&[DaemonPermission::AutomationManage])
        }
        SessionInboundMessage::WriteProjectConfig(_)
        | SessionInboundMessage::WorkspaceSetupRun(_)
        | SessionInboundMessage::WorkspaceScriptStart(_)
        | SessionInboundMessage::WorkspaceScriptStop(_)
        | SessionInboundMessage::StartWorkspaceScript(_)
        | SessionInboundMessage::CreateTerminal(_)
        | SessionInboundMessage::RenameTerminal(_)
        | SessionInboundMessage::TerminalInput(_)
        | SessionInboundMessage::KillTerminal(_)
        | SessionInboundMessage::CheckoutPrCreate(_)
        | SessionInboundMessage::CheckoutPrMerge(_)
        | SessionInboundMessage::CheckoutCommit(_)
        | SessionInboundMessage::CheckoutSwitchBranch(_)
        | SessionInboundMessage::StashSave(_)
        | SessionInboundMessage::StashPop(_)
        | SessionInboundMessage::CheckoutDiscardChanges(_)
        | SessionInboundMessage::CheckoutMerge(_)
        | SessionInboundMessage::CheckoutMergeFromBase(_)
        | SessionInboundMessage::WorkspaceBaseBranchSet(_)
        | SessionInboundMessage::CheckoutPull { .. }
        | SessionInboundMessage::CheckoutPush { .. }
        | SessionInboundMessage::SetAgentMode(_)
        | SessionInboundMessage::SetAgentModel(_)
        | SessionInboundMessage::SetAgentThinking(_)
        | SessionInboundMessage::SetAgentFeature(_)
        | SessionInboundMessage::FsFileWrite(_)
        | SessionInboundMessage::FsEntryCreate(_)
        | SessionInboundMessage::FsEntryRename(_)
        | SessionInboundMessage::FsEntryDuplicate(_)
        | SessionInboundMessage::FsEntryDelete(_)
        | SessionInboundMessage::FileUpload(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_PERMISSION)
        }
        SessionInboundMessage::AgentConfigApply(_) => {
            InboundPermissionRequirement::Any(WORKSPACE_WRITE_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::AgentSkillsGetStatus { .. } => {
            InboundPermissionRequirement::Any(DAEMON_READ_PERMISSION)
        }
        SessionInboundMessage::ProviderInstallationUpdate(_)
        | SessionInboundMessage::ProviderInstanceSecretsSet(_)
        | SessionInboundMessage::AgentSkillsReconcile { .. }
        | SessionInboundMessage::AgentSkillsUninstall { .. }
        | SessionInboundMessage::AgentSkillsSaveSelection { .. }
        | SessionInboundMessage::AgentSkillsImportLegacySelection { .. } => {
            InboundPermissionRequirement::Any(DAEMON_MANAGE_PERMISSION)
        }
        SessionInboundMessage::RefreshProvidersSnapshot(_)
        | SessionInboundMessage::GetProvidersSnapshot(_)
        | SessionInboundMessage::ProviderControlsList(_) => {
            InboundPermissionRequirement::Any(DAEMON_READ_OR_HUB_EXECUTE)
        }
        SessionInboundMessage::GetDaemonConfig(_)
        | SessionInboundMessage::DaemonGetStatus(_)
        | SessionInboundMessage::ListProviderFeatures(_)
        | SessionInboundMessage::ListAvailableProviders(_)
        | SessionInboundMessage::ProviderDiagnostic(_)
        | SessionInboundMessage::ProviderInstallationInspect(_)
        | SessionInboundMessage::ProviderInstallationCheckUpdates(_)
        | SessionInboundMessage::ProviderInstallationUpdateSubscribe(_)
        | SessionInboundMessage::ListCommands(_)
        | SessionInboundMessage::ListProviderModels(_)
        | SessionInboundMessage::ListProviderModes(_) => {
            InboundPermissionRequirement::Any(DAEMON_READ_PERMISSION)
        }
    }
}

pub(crate) fn inbound_message_type(message: &SessionInboundMessage) -> &'static str {
    match message {
        SessionInboundMessage::Ping { .. } => "ping",
        SessionInboundMessage::BrowserHostRegisterRequest(_) => "browser.host.register.request",
        SessionInboundMessage::BrowserAutomationExecuteResponse { .. } => {
            "browser.automation.execute.response"
        }
        SessionInboundMessage::SubscriptionRelease { .. } => "subscription.release.request",
        SessionInboundMessage::LegacyAgentCreate(_) => "create_agent_request",
        SessionInboundMessage::AgentCreate(_) => "agent.create.request",
        SessionInboundMessage::ValidateBranch(_) => "validate_branch_request",
        SessionInboundMessage::BranchSuggestions(_) => "branch_suggestions_request",
        SessionInboundMessage::ProjectSuggestions(_) => "project.suggestions.request",
        SessionInboundMessage::OpenProject(_) => "open_project_request",
        SessionInboundMessage::ProjectAdd(_) => "project.add.request",
        SessionInboundMessage::ProjectCreateDirectory(_) => "project.create_directory.request",
        SessionInboundMessage::WorkspaceGithubSearchRepositories(_) => {
            "workspace.github.search_repositories.request"
        }
        SessionInboundMessage::ProjectGithubClone(_) => "project.github.clone.request",
        SessionInboundMessage::ReadProjectConfig(_) => "read_project_config_request",
        SessionInboundMessage::WriteProjectConfig(_) => "write_project_config_request",
        SessionInboundMessage::WorkspaceSetupStatus(_) => "workspace_setup_status_request",
        SessionInboundMessage::WorkspaceSetupSubscribe(_) => "workspace.setup.subscribe.request",
        SessionInboundMessage::WorkspaceSetupRun(_) => "workspace.setup.run.request",
        SessionInboundMessage::WorkspaceScriptList(_) => "workspace.script.list.request",
        SessionInboundMessage::WorkspaceScriptStart(_) => "workspace.script.start.request",
        SessionInboundMessage::WorkspaceScriptStop(_) => "workspace.script.stop.request",
        SessionInboundMessage::StartWorkspaceScript(_) => "start_workspace_script_request",
        SessionInboundMessage::ListTerminals(_) => "list_terminals_request",
        SessionInboundMessage::SubscribeTerminals(_) => "subscribe_terminals_request",
        SessionInboundMessage::UnsubscribeTerminals(_) => "unsubscribe_terminals_request",
        SessionInboundMessage::CreateTerminal(_) => "create_terminal_request",
        SessionInboundMessage::RenameTerminal(_) => "terminal.rename.request",
        SessionInboundMessage::SubscribeTerminal(_) => "subscribe_terminal_request",
        SessionInboundMessage::UnsubscribeTerminal(_) => "unsubscribe_terminal_request",
        SessionInboundMessage::TerminalInput(_) => "terminal_input",
        SessionInboundMessage::KillTerminal(_) => "kill_terminal_request",
        SessionInboundMessage::CaptureTerminal(_) => "capture_terminal_request",
        SessionInboundMessage::PaseoWorktreeList(_) => "paseo_worktree_list_request",
        SessionInboundMessage::CreatePaseoWorktree(_) => "create_paseo_worktree_request",
        SessionInboundMessage::PaseoWorktreeArchive(_) => "paseo_worktree_archive_request",
        SessionInboundMessage::WorkspaceArchiveList(_) => "workspace.archive.list.request",
        SessionInboundMessage::WorkspaceRecoveryInspect(_) => "workspace.recovery.inspect.request",
        SessionInboundMessage::WorkspaceRecoveryRestore(_) => "workspace.recovery.restore.request",
        SessionInboundMessage::WorkspaceCreate(_) => "workspace.create.request",
        SessionInboundMessage::FetchAgentHistory(_) => "fetch_agent_history_request",
        SessionInboundMessage::FetchAgents(_) => "fetch_agents_request",
        SessionInboundMessage::FetchWorkspace(_) => "fetch_workspace_request",
        SessionInboundMessage::AgentMetadataUpdate(_) => "agent.metadata.update.request",
        SessionInboundMessage::WorkspaceMetadataUpdate(_) => "workspace.metadata.update.request",
        SessionInboundMessage::WorkspaceLabelUpdate(_) => "workspace.label.update.request",
        SessionInboundMessage::WorkspaceLabelDelete(_) => "workspace.label.delete.request",
        SessionInboundMessage::WorkspaceLabelDeleteInspect(_) => {
            "workspace.label.delete.inspect.request"
        }
        SessionInboundMessage::ProjectRename(_) => "project.rename.request",
        SessionInboundMessage::ProjectRemove(_) => "project.remove.request",
        SessionInboundMessage::ProjectIconSet(_) => "project.icon.set.request",
        SessionInboundMessage::ProjectIconGet(_) => "project.icon.get.request",
        SessionInboundMessage::ProjectIcon(_) => "project_icon_request",
        SessionInboundMessage::CreationSubscribe(_) => "creation.subscribe.request",
        SessionInboundMessage::FetchWorkspaces(_) => "fetch_workspaces_request",
        SessionInboundMessage::FetchAgent { .. } => "fetch_agent_request",
        SessionInboundMessage::AgentQueueSync(_) => "agent.queue.sync.request",
        SessionInboundMessage::AgentQueueWithdraw(_) => "agent.queue.withdraw.request",
        SessionInboundMessage::AgentQueuePromote(_) => "agent.queue.promote.request",
        SessionInboundMessage::SendAgentMessage(_) => "send_agent_message_request",
        SessionInboundMessage::ResumeAgent(_) => "resume_agent_request",
        SessionInboundMessage::RefreshAgent(_) => "refresh_agent_request",
        SessionInboundMessage::ListProviderSubagents { .. } => {
            "agent.provider_subagents.list.request"
        }
        SessionInboundMessage::FetchProviderSubagentTimeline { .. } => {
            "agent.provider_subagents.timeline.get.request"
        }
        SessionInboundMessage::DetachAgent { .. } => "agent.detach.request",
        SessionInboundMessage::ListBackgroundWork { .. } => "agent.background_work.list.request",
        SessionInboundMessage::StopBackgroundWork { .. } => "agent.background_work.stop.request",
        SessionInboundMessage::DeleteAgent { .. } => "delete_agent_request",
        SessionInboundMessage::ArchiveAgent { .. } => "archive_agent_request",
        SessionInboundMessage::UpdateAgent { .. } => "update_agent_request",
        SessionInboundMessage::CancelAgent { .. } => "cancel_agent_request",
        SessionInboundMessage::AgentPermissionResponse { .. } => "agent_permission_response",
        SessionInboundMessage::AgentTimelineSetSubscription(_) => {
            "agent.timeline.set_subscription.request"
        }
        SessionInboundMessage::SessionEventsSetSubscription(_) => {
            "session.events.set_subscription.request"
        }
        SessionInboundMessage::AgentTimelineAppend(_) => "agent.timeline.append.request",
        SessionInboundMessage::AgentTimelineSearch(_) => "agent.timeline.search.request",
        SessionInboundMessage::AgentTimelineListPrompts(_) => "agent.timeline.list_prompts.request",
        SessionInboundMessage::FetchAgentTimeline(_) => "fetch_agent_timeline_request",
        SessionInboundMessage::WaitForFinish(_) => "wait_for_finish_request",
        SessionInboundMessage::PluginRegistryList(_) => "plugin.registry.list.request",
        SessionInboundMessage::PluginRegistryGet(_) => "plugin.registry.get.request",
        SessionInboundMessage::PluginCatalogGet(_) => "plugin.catalog.get.request",
        SessionInboundMessage::PluginList(_) => "plugin.list.request",
        SessionInboundMessage::PluginLogsGet(_) => "plugin.logs.get.request",
        SessionInboundMessage::PluginDirectoryInstall(_) => "plugin.directory.install.request",
        SessionInboundMessage::PluginDirectoryInspect(_) => "plugin.directory.inspect.request",
        SessionInboundMessage::PluginSourceInstall(_) => "plugin.source.install.request",
        SessionInboundMessage::PluginSourceUpdatePreview(_) => {
            "plugin.source.update.preview.request"
        }
        SessionInboundMessage::PluginSourceUpdateApply(_) => "plugin.source.update.apply.request",
        SessionInboundMessage::PluginRpcInvoke(_) => "plugin.rpc.invoke.request",
        SessionInboundMessage::PluginRpcSubscribe(_) => "plugin.rpc.subscribe.request",
        SessionInboundMessage::PluginReload(_) => "plugin.reload.request",
        SessionInboundMessage::PluginEnable(_) => "plugin.enable.request",
        SessionInboundMessage::PluginSetRequired(_) => "plugin.set_required.request",
        SessionInboundMessage::PluginDisable(_) => "plugin.disable.request",
        SessionInboundMessage::PluginRemove(_) => "plugin.remove.request",
        SessionInboundMessage::WorkspacePinSet { .. } => "workspace.pin.set.request",
        SessionInboundMessage::AgentProviderSwitch(_) => "agent.provider.switch.request",
        SessionInboundMessage::AgentRewind { .. } => "agent.rewind.request",
        SessionInboundMessage::FetchRecentProviderSessions(_) => {
            "fetch_recent_provider_sessions_request"
        }
        SessionInboundMessage::ImportAgent(_) => "import_agent_request",
        SessionInboundMessage::ClientHeartbeat(_) => "client_heartbeat",
        SessionInboundMessage::ClearAgentAttention { .. } => "clear_agent_attention",
        SessionInboundMessage::RegisterPushToken { .. } => "register_push_token",
        SessionInboundMessage::PushUnregister { .. } => "push.unregister.request",
        SessionInboundMessage::AgentForkContext { .. } => "agent.fork_context.request",
        SessionInboundMessage::WorkspaceTitleSet { .. } => "workspace.title.set.request",
        SessionInboundMessage::WorkspaceClearAttention { .. } => {
            "workspace.clear_attention.request"
        }
        SessionInboundMessage::WorkspaceMarkUnread { .. } => "workspace.mark_unread.request",
        SessionInboundMessage::WorkspaceLabelList { .. } => "workspace.label.list.request",
        SessionInboundMessage::WorkspaceLabelAssignmentSet { .. } => {
            "workspace.label.assignment.set.request"
        }
        SessionInboundMessage::ArchiveWorkspace { .. } => "archive_workspace_request",
        SessionInboundMessage::WorkspaceArchiveInspect { .. } => {
            "workspace.archive.inspect.request"
        }
        SessionInboundMessage::WorkspaceArchiveUndo { .. } => "workspace.archive.undo.request",
        SessionInboundMessage::ProjectList { .. } => "project.list.request",
        SessionInboundMessage::RestartServer { .. } => "restart_server_request",
        SessionInboundMessage::DaemonUpdate { .. } => "daemon.update.request",
        SessionInboundMessage::ProviderUsageList { .. } => "provider.usage.list.request",
        SessionInboundMessage::UsageListReports(_) => "usage.list_reports.request",
        SessionInboundMessage::CheckoutStatus { .. } => "checkout_status_request",
        SessionInboundMessage::CheckoutPrStatus { .. } => "checkout_pr_status_request",
        SessionInboundMessage::PullRequestTimeline(_) => "pull_request_timeline_request",
        SessionInboundMessage::CheckoutForgeGetCheckDetails(_) => {
            "checkout.forge.get_check_details.request"
        }
        SessionInboundMessage::CheckoutGithubGetCheckDetails(_) => {
            "checkout.github.get_check_details.request"
        }
        SessionInboundMessage::ForgeSearch(_) => "forge.search.request",
        SessionInboundMessage::GithubSearch(_) => "github_search_request",
        SessionInboundMessage::CheckoutPrCreate(_) => "checkout_pr_create_request",
        SessionInboundMessage::CheckoutPrMerge(_) => "checkout_pr_merge_request",
        SessionInboundMessage::CheckoutCommit(_) => "checkout_commit_request",
        SessionInboundMessage::CheckoutRefresh { .. } => "checkout.refresh.request",
        SessionInboundMessage::CheckoutSwitchBranch(_) => "checkout_switch_branch_request",
        SessionInboundMessage::StashSave(_) => "stash_save_request",
        SessionInboundMessage::StashPop(_) => "stash_pop_request",
        SessionInboundMessage::CheckoutDiscardChanges(_) => "checkout.discard_changes.request",
        SessionInboundMessage::StashList(_) => "stash_list_request",
        SessionInboundMessage::CheckoutMerge(_) => "checkout_merge_request",
        SessionInboundMessage::CheckoutMergeFromBase(_) => "checkout_merge_from_base_request",
        SessionInboundMessage::WorkspaceBaseBranchSet(_) => "workspace.base_branch.set.request",
        SessionInboundMessage::CheckoutDiffGet(_) => "checkout.diff.get.request",
        SessionInboundMessage::SubscribeCheckoutDiffRequest(_) => "subscribe_checkout_diff_request",
        SessionInboundMessage::UnsubscribeCheckoutDiffRequest(_) => {
            "unsubscribe_checkout_diff_request"
        }
        SessionInboundMessage::DiffSubscribe(_) => "diff.subscribe.request",
        SessionInboundMessage::DiffUnsubscribe(_) => "diff.unsubscribe.request",
        SessionInboundMessage::CheckoutPull { .. } => "checkout_pull_request",
        SessionInboundMessage::CheckoutPush { .. } => "checkout_push_request",
        SessionInboundMessage::SetAgentMode(_) => "set_agent_mode_request",
        SessionInboundMessage::SetAgentModel(_) => "set_agent_model_request",
        SessionInboundMessage::SetAgentThinking(_) => "set_agent_thinking_request",
        SessionInboundMessage::SetAgentFeature(_) => "set_agent_feature_request",
        SessionInboundMessage::AgentConfigApply(_) => "agent.config.apply.request",
        SessionInboundMessage::AgentSkillsGetStatus { .. } => "agent.skills.get_status.request",
        SessionInboundMessage::AgentSkillsReconcile { .. } => "agent.skills.reconcile.request",
        SessionInboundMessage::AgentSkillsUninstall { .. } => "agent.skills.uninstall.request",
        SessionInboundMessage::AgentSkillsSaveSelection { .. } => {
            "agent.skills.save_selection.request"
        }
        SessionInboundMessage::AgentSkillsImportLegacySelection { .. } => {
            "agent.skills.import_legacy_selection.request"
        }
        SessionInboundMessage::GetDaemonConfig(_) => "get_daemon_config_request",
        SessionInboundMessage::HostsList(_) => "hosts.list.request",
        SessionInboundMessage::HostsAdd(_) => "hosts.add.request",
        SessionInboundMessage::HostsUpdate(_) => "hosts.update.request",
        SessionInboundMessage::HostsRemove(_) => "hosts.remove.request",
        SessionInboundMessage::HostsRouteOpen(_) => "hosts.route.open.request",
        SessionInboundMessage::HostsLinkOpen(_) => "hosts.link.open.request",
        SessionInboundMessage::HostsRouteFrame(_) => "hosts.route.frame.request",
        SessionInboundMessage::HostsRouteClose(_) => "hosts.route.close.request",
        SessionInboundMessage::HostsLinkAck(_) => "hosts.link.ack.request",
        SessionInboundMessage::McpServerGetStatus(_) => "mcp_server.get_status.request",
        SessionInboundMessage::McpServerConfigure(_) => "mcp_server.configure.request",
        SessionInboundMessage::McpServerAccessList(_) => "mcp_server.access.list.request",
        SessionInboundMessage::McpServerTokensCreate(_) => "mcp_server.tokens.create.request",
        SessionInboundMessage::McpServerCredentialsRevoke(_) => {
            "mcp_server.credentials.revoke.request"
        }
        SessionInboundMessage::McpServerApprovalsDecide(_) => "mcp_server.approvals.decide.request",
        SessionInboundMessage::McpServerApprovalCodesCreate(_) => {
            "mcp_server.approval_codes.create.request"
        }
        SessionInboundMessage::AuthenticationListSources(_) => {
            "authentication.list_sources.request"
        }
        SessionInboundMessage::AuthenticationStart(_) => "authentication.start.request",
        SessionInboundMessage::AuthenticationObserveAttempt(_) => {
            "authentication.observe_attempt.request"
        }
        SessionInboundMessage::AuthenticationInput(_) => "authentication.input.request",
        SessionInboundMessage::AuthenticationCancel(_) => "authentication.cancel.request",
        SessionInboundMessage::AuthenticationDisconnect(_) => "authentication.disconnect.request",
        SessionInboundMessage::AuthenticationRevoke(_) => "authentication.revoke.request",
        SessionInboundMessage::TunnelProvidersList(_) => "tunnel.providers.list.request",
        SessionInboundMessage::TunnelExposuresList(_) => "tunnel.exposures.list.request",
        SessionInboundMessage::TunnelExposureOpen(_) => "tunnel.exposure.open.request",
        SessionInboundMessage::TunnelExposureClose(_) => "tunnel.exposure.close.request",
        SessionInboundMessage::WorkspaceScriptTunnelOpen(_) => {
            "workspace.script.tunnel.open.request"
        }
        SessionInboundMessage::WorkspaceScriptTunnelClose(_) => {
            "workspace.script.tunnel.close.request"
        }
        SessionInboundMessage::NetworkTunnelCreateTicket(_) => {
            "network.tunnel.create_ticket.request"
        }
        SessionInboundMessage::DaemonTailscaleSet(_) => "daemon.tailscale.set.request",
        SessionInboundMessage::SetDaemonConfig(_) => "set_daemon_config_request",
        SessionInboundMessage::DaemonConfigReload(_) => "daemon.config.reload.request",
        SessionInboundMessage::DaemonGetPairingOffer(_) => "daemon.get_pairing_offer.request",
        SessionInboundMessage::DaemonGetStatus(_) => "daemon.get_status.request",
        SessionInboundMessage::ShutdownServer(_) => "shutdown_server_request",
        SessionInboundMessage::ListProviderFeatures(_) => "list_provider_features_request",
        SessionInboundMessage::ListAvailableProviders(_) => "list_available_providers_request",
        SessionInboundMessage::RefreshProvidersSnapshot(_) => "refresh_providers_snapshot_request",
        SessionInboundMessage::GetProvidersSnapshot(_) => "get_providers_snapshot_request",
        SessionInboundMessage::ProviderControlsList(_) => "provider.controls.list.request",
        SessionInboundMessage::ProviderDiagnostic(_) => "provider_diagnostic_request",
        SessionInboundMessage::ProviderInstallationInspect(_) => {
            "provider.installation.inspect.request"
        }
        SessionInboundMessage::ProviderInstallationCheckUpdates(_) => {
            "provider.installation.check_updates.request"
        }
        SessionInboundMessage::ProviderInstanceSecretsSet(_) => {
            "provider.instance.secrets.set.request"
        }
        SessionInboundMessage::ProviderInstallationUpdate(_) => {
            "provider.installation.update.request"
        }
        SessionInboundMessage::ProviderInstallationUpdateSubscribe(_) => {
            "provider.installation.update.subscribe.request"
        }
        SessionInboundMessage::ListProviderModels(_) => "list_provider_models_request",
        SessionInboundMessage::ListProviderModes(_) => "list_provider_modes_request",
        SessionInboundMessage::Diagnostics { .. } => "diagnostics.request",
        SessionInboundMessage::DirectorySuggestions(_) => "directory_suggestions_request",
        SessionInboundMessage::FsFileSubscribe(_) => "fs.file.subscribe.request",
        SessionInboundMessage::FsFileUnsubscribe(_) => "fs.file.unsubscribe.request",
        SessionInboundMessage::FsFileWrite(_) => "fs.file.write.request",
        SessionInboundMessage::FsEntryCreate(_) => "fs.entry.create.request",
        SessionInboundMessage::FsEntryRename(_) => "fs.entry.rename.request",
        SessionInboundMessage::FsEntryDuplicate(_) => "fs.entry.duplicate.request",
        SessionInboundMessage::FsEntryDelete(_) => "fs.entry.delete.request",
        SessionInboundMessage::FileDownloadToken(_) => "file_download_token_request",
        SessionInboundMessage::ChatCreate(_) => "chat/create",
        SessionInboundMessage::ChatList(_) => "chat/list",
        SessionInboundMessage::ChatInspect(_) => "chat/inspect",
        SessionInboundMessage::ChatDelete(_) => "chat/delete",
        SessionInboundMessage::ChatPost(_) => "chat/post",
        SessionInboundMessage::ChatRead(_) => "chat/read",
        SessionInboundMessage::ChatWait(_) => "chat/wait",
        SessionInboundMessage::LoopRun(_) => "loop/run",
        SessionInboundMessage::LoopList(_) => "loop/list",
        SessionInboundMessage::LoopInspect(_) => "loop/inspect",
        SessionInboundMessage::LoopLogs(_) => "loop/logs",
        SessionInboundMessage::LoopStop(_) => "loop/stop",
        SessionInboundMessage::DaemonClientsListRequest(_) => "daemon.clients.list.request",
        SessionInboundMessage::AccessStatusGet(_) => "access.status.get.request",
        SessionInboundMessage::AccessPolicySet(_) => "access.policy.set.request",
        SessionInboundMessage::AccessAccountsList(_) => "access.accounts.list.request",
        SessionInboundMessage::AccessAccountUpdate(_) => "access.account.update.request",
        SessionInboundMessage::AccessAccountAvatarSet(_) => "access.account.avatar.set.request",
        SessionInboundMessage::AccessAccountAvatarGet(_) => "access.account.avatar.get.request",
        SessionInboundMessage::AccessAccountRevoke(_) => "access.account.revoke.request",
        SessionInboundMessage::AccessAccountUpsertExternal(_) => {
            "access.account.upsert_external.request"
        }
        SessionInboundMessage::AccessCredentialRevoke(_) => "access.credential.revoke.request",
        SessionInboundMessage::AccessInvitationCreate(_) => "access.invitation.create.request",
        SessionInboundMessage::AccessInvitationList(_) => "access.invitation.list.request",
        SessionInboundMessage::AccessInvitationRevoke(_) => "access.invitation.revoke.request",
        SessionInboundMessage::AccessSessionEvict(_) => "access.session.evict.request",
        SessionInboundMessage::AccessSessionSetScope(_) => "access.session.set_scope.request",
        SessionInboundMessage::DaemonAuthPasswordSetRequest(_) => {
            "daemon.auth.password.set.request"
        }
        SessionInboundMessage::HubConnect(_) => "hub.management.daemon.connect.request",
        SessionInboundMessage::HubGetStatus(_) => "hub.management.daemon.get_status.request",
        SessionInboundMessage::HubDisconnect(_) => "hub.management.daemon.disconnect.request",
        SessionInboundMessage::HubPermissionsUpdate(_) => {
            "hub.management.daemon.permissions.update.request"
        }
        SessionInboundMessage::HubExecutionAgentCreate(_) => "hub.execution.agent.create.request",
        SessionInboundMessage::HubExecutionAgentValidate(_) => {
            "hub.execution.agent.validate.request"
        }
        SessionInboundMessage::HubExecutionControl(_) => "hub.execution.control.request",
        SessionInboundMessage::ScheduleList(_) => "schedule/list",
        SessionInboundMessage::ScheduleCreate(_) => "schedule/create",
        SessionInboundMessage::ScheduleInspect(_) => "schedule/inspect",
        SessionInboundMessage::ScheduleLogs(_) => "schedule/logs",
        SessionInboundMessage::SchedulePause(_) => "schedule/pause",
        SessionInboundMessage::ScheduleResume(_) => "schedule/resume",
        SessionInboundMessage::ScheduleDelete(_) => "schedule/delete",
        SessionInboundMessage::ScheduleRunOnce(_) => "schedule/run-once",
        SessionInboundMessage::ScheduleUpdate(_) => "schedule/update",
        SessionInboundMessage::ListCommands(_) => "list_commands_request",
        SessionInboundMessage::FileExplorer(_) => "file_explorer_request",
        SessionInboundMessage::FileUpload(_) => "file.upload.request",
    }
}

pub(crate) fn inbound_request_id(message: &SessionInboundMessage) -> Option<&str> {
    match message {
        SessionInboundMessage::BrowserHostRegisterRequest(payload) => Some(&payload.request_id),
        SessionInboundMessage::BrowserAutomationExecuteResponse { payload } => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::ClearAgentAttention { request_id, .. } => request_id.as_deref(),
        SessionInboundMessage::PushUnregister { request_id, .. } => Some(request_id),
        SessionInboundMessage::Ping { request_id, .. }
        | SessionInboundMessage::SubscriptionRelease { request_id, .. }
        | SessionInboundMessage::FetchAgent { request_id, .. }
        | SessionInboundMessage::AgentPermissionResponse { request_id, .. } => {
            Some(request_id.as_str())
        }
        SessionInboundMessage::LegacyAgentCreate(payload)
        | SessionInboundMessage::AgentCreate(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::WorkspaceCreate(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchAgentHistory(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchAgents(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchWorkspace(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentMetadataUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceMetadataUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchWorkspaces(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::AgentQueueSync(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentQueueWithdraw(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentQueuePromote(payload) => Some(&payload.request_id),
        SessionInboundMessage::SendAgentMessage(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::AgentProviderSwitch(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::FetchRecentProviderSessions(payload) => Some(&payload.request_id),
        SessionInboundMessage::ImportAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::ResumeAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::RefreshAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::DeleteAgent { request_id, .. }
        | SessionInboundMessage::ArchiveAgent { request_id, .. }
        | SessionInboundMessage::ListProviderSubagents { request_id, .. }
        | SessionInboundMessage::FetchProviderSubagentTimeline { request_id, .. }
        | SessionInboundMessage::DetachAgent { request_id, .. }
        | SessionInboundMessage::ListBackgroundWork { request_id, .. }
        | SessionInboundMessage::StopBackgroundWork { request_id, .. }
        | SessionInboundMessage::UpdateAgent { request_id, .. } => Some(request_id),
        SessionInboundMessage::CancelAgent { request_id, .. } => request_id.as_deref(),
        SessionInboundMessage::AgentTimelineSetSubscription(payload) => {
            Some(payload.request_id.as_str())
        }
        SessionInboundMessage::SessionEventsSetSubscription(payload) => {
            Some(payload.request_id.as_str())
        }
        SessionInboundMessage::AgentTimelineAppend(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::AgentTimelineSearch(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::AgentTimelineListPrompts(payload) => {
            Some(payload.request_id.as_str())
        }
        SessionInboundMessage::FetchAgentTimeline(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::WaitForFinish(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::GetDaemonConfig(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::SetDaemonConfig(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRegistryList(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRegistryGet(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginCatalogGet(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginList(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginLogsGet(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDirectoryInstall(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDirectoryInspect(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginSourceInstall(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginSourceUpdatePreview(payload) => {
            Some(payload.request_id.as_str())
        }
        SessionInboundMessage::PluginSourceUpdateApply(payload) => {
            Some(payload.request_id.as_str())
        }
        SessionInboundMessage::PluginRpcInvoke(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRpcSubscribe(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginReload(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginEnable(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginSetRequired(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginDisable(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::PluginRemove(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::WorkspacePinSet { request_id, .. }
        | SessionInboundMessage::ProjectList { request_id, .. }
        | SessionInboundMessage::CheckoutStatus { request_id, .. }
        | SessionInboundMessage::CheckoutPrStatus { request_id, .. }
        | SessionInboundMessage::CheckoutPull { request_id, .. }
        | SessionInboundMessage::CheckoutPush { request_id, .. } => Some(request_id.as_str()),
        SessionInboundMessage::UsageListReports(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::CheckoutPrCreate(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::CheckoutPrMerge(payload) => Some(payload.request_id.as_str()),
        SessionInboundMessage::CheckoutCommit(payload) => Some(payload.request_id.as_str()),
        other => paseo_protocol::request_id(other),
    }
}

async fn send_authorization_denied(
    services: &DaemonServices,
    ctx: &SessionContext,
    message: &SessionInboundMessage,
) {
    let requirement = match required_permission_for_inbound(message) {
        InboundPermissionRequirement::None => Requirement::Any(Vec::new()),
        InboundPermissionRequirement::Any(required) => Requirement::Any(required.to_vec()),
        InboundPermissionRequirement::All(required) => Requirement::All(required.to_vec()),
    };
    let operation = inbound_message_type(message);
    services.plugin.denied(
        ctx,
        operation,
        requirement.to_json(),
        &format!("Session is not authorized for {operation}"),
    );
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

/// Whether the message stays within the scope of the session.
pub(crate) async fn check_scope(
    ctx: &SessionContext,
    message: &SessionInboundMessage,
) -> Result<(), String> {
    match ctx.scope().filter(|guard| guard.limits()) {
        Some(guard) => guard.inbound(message).await,
        None => Ok(()),
    }
}

pub(crate) async fn send_scope_denied(
    services: &DaemonServices,
    ctx: &SessionContext,
    message: &SessionInboundMessage,
    reason: String,
) {
    let operation = inbound_message_type(message);
    let requirement = Requirement::Scope.to_json();
    services.plugin.denied(ctx, operation, requirement, &reason);
    if let Some(request_id) = inbound_request_id(message).filter(|id| !id.is_empty()) {
        let code = Some("access_denied".to_owned());
        ctx.send_rpc_error(request_id, Some(operation.to_owned()), reason, code)
            .await;
    }
}

fn installation_result<T>(
    result: Result<Option<T>, String>,
) -> (RequiredNullable<T>, RequiredNullable<String>) {
    match result {
        Ok(value) => (value.into(), None.into()),
        Err(error) => (None.into(), Some(error).into()),
    }
}

// Construct the future in a separate frame so the debug build's match
// doesn't reserve a stack temporary for every handler before boxing it.
#[inline(never)]
fn box_handler<F>(make: impl FnOnce() -> F) -> futures_util::future::BoxFuture<'static, ()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    Box::pin(make())
}

// Keep the largest handler's future out of every connection's read loop.
// Each arm has its own poll function, and only the selected arm is boxed.
macro_rules! boxed_handlers {
    ($message:expr, $($pattern:pat => $body:block)*) => {
        match $message {
            $($pattern => box_handler(move || async move $body),)*
        }
    };
}

pub(crate) async fn dispatch(
    services: Arc<DaemonServices>,
    ctx: SessionContext,
    message: SessionInboundMessage,
) {
    if !ctx.allows_inbound(&message) {
        send_authorization_denied(&services, &ctx, &message).await;
        return;
    }
    if let Err(reason) = check_scope(&ctx, &message).await {
        send_scope_denied(&services, &ctx, &message, reason).await;
        return;
    }

    let mut caller = caller::Caller::of(&ctx);
    if let Some(agent_id) = acting_agent(&message) {
        caller = caller.with_agent(agent_id);
    }
    caller::scope(caller, request_handler(services, ctx, message)).await;
}

/// The agent on whose behalf the client says it makes the request.
fn acting_agent(message: &SessionInboundMessage) -> Option<&str> {
    match message {
        SessionInboundMessage::SendAgentMessage(payload) => {
            payload.source_agent_id.as_ref().map(|id| id.as_str())
        }
        SessionInboundMessage::LegacyAgentCreate(payload)
        | SessionInboundMessage::AgentCreate(payload) => payload.fields.caller_agent_id.as_deref(),
        SessionInboundMessage::WorkspaceCreate(payload) => payload.caller_agent_id.as_deref(),
        _ => None,
    }
    .filter(|id| !id.is_empty())
}

// In unoptimized builds the match can reserve stack space for temporaries
// from every arm. Return before polling the handler so it gets that space back.
fn request_handler(
    services: Arc<DaemonServices>,
    ctx: SessionContext,
    message: SessionInboundMessage,
) -> futures_util::future::BoxFuture<'static, ()> {
    boxed_handlers! { message,
        SessionInboundMessage::ClearAgentAttention { request_id, agent_id } => {
            services.agent.clear_agent_attention(&ctx, request_id, agent_id).await;
        }
        SessionInboundMessage::ClientHeartbeat(mut heartbeat) => {
            heartbeat.app_visibility_changed_at.get_or_insert_with(|| heartbeat.last_activity_at.clone());
            services.clients.heartbeat(ctx.connection_id(), &heartbeat);
            if heartbeat.app_visible
                && let Some(id) = heartbeat.focused_terminal_id.as_value()
            {
                services.workspace.terminals().clear_attention(id.trim());
            }
            let token = {
                let mut source = ctx.owned_streams.lock().expect("owned streams mutex poisoned");
                source.heartbeat = Some(*heartbeat);
                source.push_token.clone()
            };
            if let Some(token) = token {
                services.push.renew(&token, None);
            }
        }
        SessionInboundMessage::RegisterPushToken { token, preferences } => {
            let token = token.trim();
            if !token.is_empty() {
                ctx.owned_streams.lock().expect("owned streams mutex poisoned").push_token = Some(token.to_owned());
                services.push.renew(token, preferences);
            }
        }
        SessionInboundMessage::PushUnregister { token, request_id } => {
            let token = token.trim();
            services.push.revoke(token);
            {
                let mut source = ctx.owned_streams.lock().expect("owned streams mutex poisoned");
                if source.push_token.as_deref() == Some(token) {
                    source.push_token = None;
                }
            }
            ctx.send_session(SessionOutboundMessage::PushUnregisterResponse {
                payload: Box::new(paseo_protocol::PushUnregisterResponsePayload { request_id }),
            }).await;
        }
        SessionInboundMessage::FetchRecentProviderSessions(payload) => {
            services.agent.handle(&ctx, AgentRequest::Recent(payload)).await;
        }
        SessionInboundMessage::ImportAgent(payload) => {
            services.agent.handle(&ctx, AgentRequest::Import(payload)).await;
        }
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
        SessionInboundMessage::BrowserHostRegisterRequest(payload) => {
            services.browser.register(&ctx, *payload, true).await;
        }
        SessionInboundMessage::BrowserAutomationExecuteResponse { payload } => {
            services.browser.receive(&ctx, *payload);
        }
        SessionInboundMessage::SubscriptionRelease {
            request_id,
            subscription_id,
        } => {
            ctx.release_subscription(request_id, subscription_id).await;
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
        SessionInboundMessage::DeleteAgent {
            request_id,
            agent_id,
        } => {
            services
                .agent
                .delete_agent(&ctx, request_id, agent_id)
                .await;
        }
        SessionInboundMessage::AgentMetadataUpdate(payload) => {
            services.agent.update_metadata(&ctx, *payload).await;
        }
        SessionInboundMessage::FetchAgentHistory(payload) => {
            services.agent.fetch_history(&ctx, *payload).await;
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
        SessionInboundMessage::AgentQueueSync(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::QueueSync(payload))
                .await;
        }
        SessionInboundMessage::AgentQueueWithdraw(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::QueueWithdraw(payload))
                .await;
        }
        SessionInboundMessage::AgentQueuePromote(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::QueuePromote(payload))
                .await;
        }
        SessionInboundMessage::SendAgentMessage(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::Send(payload))
                .await;
        }
        SessionInboundMessage::ResumeAgent(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::Resume(payload))
                .await;
        }
        SessionInboundMessage::RefreshAgent(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::Refresh(payload))
                .await;
        }
        SessionInboundMessage::ArchiveAgent {
            request_id,
            agent_id,
        } => {
            services
                .agent
                .archive_agent(&ctx, request_id, agent_id)
                .await;
        }
        SessionInboundMessage::UpdateAgent {
            request_id,
            agent_id,
            name,
            labels,
        } => {
            services
                .agent
                .update_agent(&ctx, request_id, agent_id, name, labels)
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
        SessionInboundMessage::ValidateBranch(payload) => {
            services
                .workspace
                .handle_validate_branch(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::BranchSuggestions(payload) => {
            services
                .workspace
                .handle_branch_suggestions(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::ProjectSuggestions(payload) => {
            services
                .workspace
                .handle_project_suggestions(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::OpenProject(payload) => {
            services.workspace.handle_open_project(&ctx, *payload).await;
        }
        SessionInboundMessage::ProjectAdd(payload) => {
            services.workspace.handle_project_add(&ctx, *payload).await;
        }
        SessionInboundMessage::ProjectCreateDirectory(payload) => {
            services
                .workspace
                .handle_project_create_directory(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceGithubSearchRepositories(payload) => {
            services
                .workspace
                .handle_workspace_github_search_repositories(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::ProjectGithubClone(payload) => {
            services
                .workspace
                .handle_project_github_clone(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::ReadProjectConfig(payload) => {
            services
                .workspace
                .handle_read_project_config(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WriteProjectConfig(payload) => {
            services
                .workspace
                .handle_write_project_config(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceSetupStatus(payload) => {
            services
                .workspace
                .handle_workspace_setup_status(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceSetupSubscribe(payload) => {
            services
                .workspace
                .handle_workspace_setup_subscribe(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceSetupRun(payload) => {
            services
                .workspace
                .handle_workspace_setup_run(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceScriptList(payload) => {
            services
                .workspace
                .handle_workspace_script_list(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceScriptStart(payload) => {
            services
                .workspace
                .handle_workspace_script_start(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceScriptStop(payload) => {
            services
                .workspace
                .handle_workspace_script_stop(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::StartWorkspaceScript(payload) => {
            services
                .workspace
                .handle_start_workspace_script(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::ListTerminals(payload) => {
            crate::services::terminal::list_terminals(&ctx, &services.workspace, *payload).await;
        }
        SessionInboundMessage::SubscribeTerminals(payload) => {
            crate::services::terminal::subscribe_terminals(&ctx, &services.workspace, *payload)
                .await;
        }
        SessionInboundMessage::UnsubscribeTerminals(payload) => {
            crate::services::terminal::unsubscribe_terminals(&ctx, *payload).await;
        }
        SessionInboundMessage::CreateTerminal(payload) => {
            crate::services::terminal::create_terminal(&ctx, &services.workspace, *payload).await;
        }
        SessionInboundMessage::RenameTerminal(payload) => {
            crate::services::terminal::rename_terminal(&ctx, &services.workspace, *payload).await;
        }
        SessionInboundMessage::SubscribeTerminal(payload) => {
            crate::services::terminal::subscribe_terminal(&ctx, &services.workspace, *payload)
                .await;
        }
        SessionInboundMessage::UnsubscribeTerminal(payload) => {
            crate::services::terminal::unsubscribe_terminal(&ctx, *payload).await;
        }
        SessionInboundMessage::TerminalInput(payload) => {
            crate::services::terminal::terminal_input(&ctx, &services.workspace, *payload);
        }
        SessionInboundMessage::KillTerminal(payload) => {
            crate::services::terminal::kill_terminal(&ctx, &services.workspace, *payload).await;
        }
        SessionInboundMessage::CaptureTerminal(payload) => {
            crate::services::terminal::capture_terminal(&ctx, &services.workspace, *payload)
                .await;
        }
        SessionInboundMessage::PaseoWorktreeList(payload) => {
            services
                .workspace
                .handle_paseo_worktree_list(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::CreatePaseoWorktree(payload) => {
            services
                .workspace
                .handle_create_paseo_worktree(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::PaseoWorktreeArchive(payload) => {
            services
                .workspace
                .handle_paseo_worktree_archive(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceArchiveList(payload) => {
            services
                .workspace
                .handle_workspace_archive_list(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceRecoveryInspect(payload) => {
            services
                .workspace
                .handle_workspace_recovery_inspect(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceRecoveryRestore(payload) => {
            services
                .workspace
                .handle_workspace_recovery_restore(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceCreate(payload) => {
            services
                .workspace
                .handle(
                    &ctx,
                    WorkspaceRequest::Create(payload, services.agent.clone()),
                )
                .await;
        }
        SessionInboundMessage::CreationSubscribe(request) => {
            services
                .workspace
                .handle_creation_subscribe(&ctx, *request)
                .await;
        }
        SessionInboundMessage::FetchWorkspace(payload) => {
            services
                .workspace
                .handle_fetch_workspace(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::WorkspaceMetadataUpdate(payload) => {
            services
                .workspace
                .handle_metadata_update(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::FetchWorkspaces(payload) => {
            services
                .workspace
                .handle(&ctx, WorkspaceRequest::Fetch(payload))
                .await;
        }
        SessionInboundMessage::PluginRegistryList(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::RegistryList(payload))
                .await;
        }
        SessionInboundMessage::PluginRegistryGet(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::RegistryGet(payload))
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
        SessionInboundMessage::PluginSourceUpdatePreview(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::UpdatePreview(payload))
                .await;
        }
        SessionInboundMessage::PluginSourceUpdateApply(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::UpdateApply(payload))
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
            let _config = services.config_gate.read().await;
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
        SessionInboundMessage::PluginSetRequired(payload) => {
            services
                .plugin
                .handle(&ctx, PluginRequest::SetRequired(payload))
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
        SessionInboundMessage::AgentTimelineSetSubscription(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SetTimelineSubscription(payload))
                .await;
        }
        SessionInboundMessage::SessionEventsSetSubscription(payload) => {
            let wants_checkout = payload
                .events
                .contains(&SessionEventSubscription::CheckoutStatusUpdate);
            services
                .agent
                .handle(&ctx, AgentRequest::SetEventsSubscription(payload))
                .await;
            services.events.register(&ctx);
            if wants_checkout {
                services
                    .workspace
                    .git()
                    .reset_status_fingerprints(ctx.connection_id());
                services.workspace.kick_observer();
            }
        }
        SessionInboundMessage::AgentTimelineAppend(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::AppendTimeline(payload))
                .await;
        }
        SessionInboundMessage::AgentTimelineSearch(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SearchTimeline(payload))
                .await;
        }
        SessionInboundMessage::AgentTimelineListPrompts(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ListTimelinePrompts(payload))
                .await;
        }
        SessionInboundMessage::FetchAgentTimeline(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::FetchTimeline(payload))
                .await;
        }
        SessionInboundMessage::WaitForFinish(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::WaitForFinish(payload))
                .await;
        }
        SessionInboundMessage::AgentProviderSwitch(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SwitchProvider(payload))
                .await;
        }
        SessionInboundMessage::AgentRewind {
            request_id,
            agent_id,
            message_id,
            mode,
        } => {
            services
                .agent
                .handle(
                    &ctx,
                    AgentRequest::Rewind {
                        request_id,
                        agent_id,
                        message_id,
                        mode,
                    },
                )
                .await;
        }
        SessionInboundMessage::AgentForkContext {
            request_id,
            agent_id,
            boundary_cursor,
            boundary_message_id,
        } => {
            services
                .agent
                .handle(
                    &ctx,
                    AgentRequest::ForkContext {
                        request_id,
                        agent_id,
                        boundary_cursor,
                        boundary_message_id,
                    },
                )
                .await;
        }
        SessionInboundMessage::WorkspaceTitleSet {
            workspace_id,
            title,
            request_id,
        } => {
            services
                .workspace
                .handle_title_set(&ctx, workspace_id, title.into_option(), request_id)
                .await;
        }
        SessionInboundMessage::WorkspaceMarkUnread {
            workspace_id,
            request_id,
        } => {
            services
                .workspace
                .handle_mark_unread(&services.agent, &ctx, workspace_id, request_id)
                .await;
        }
        SessionInboundMessage::WorkspaceClearAttention {
            workspace_id,
            request_id,
        } => {
            services
                .workspace
                .handle_clear_attention(&services.agent, &ctx, workspace_id, request_id)
                .await;
        }
        SessionInboundMessage::WorkspaceLabelList {
            request_id,
            subscribe,
            sync,
        } => {
            services
                .workspace
                .handle_label_list(&ctx, request_id, subscribe, sync)
                .await;
        }
        SessionInboundMessage::WorkspaceLabelAssignmentSet {
            request_id,
            workspace_id,
            label,
            assigned,
        } => {
            services
                .workspace
                .handle_label_assignment_set(&ctx, request_id, workspace_id, label, assigned)
                .await;
        }
        SessionInboundMessage::WorkspaceLabelUpdate(request) => {
            let result = services
                .workspace
                .update_label(&request)
                .await
                .map(|(payload, ids)| {
                    (
                        SessionOutboundMessage::WorkspaceLabelUpdateResponse {
                            payload: Box::new(payload),
                        },
                        ids,
                    )
                });
            reply_label(
                &services,
                &ctx,
                request.request_id,
                "workspace.label.update.request",
                result,
            )
            .await;
        }
        SessionInboundMessage::WorkspaceLabelDelete(request) => {
            let result = services
                .workspace
                .delete_label(&request)
                .await
                .map(|(payload, ids)| {
                    (
                        SessionOutboundMessage::WorkspaceLabelDeleteResponse {
                            payload: Box::new(payload),
                        },
                        ids,
                    )
                });
            reply_label(
                &services,
                &ctx,
                request.request_id,
                "workspace.label.delete.request",
                result,
            )
            .await;
        }
        SessionInboundMessage::WorkspaceLabelDeleteInspect(request) => {
            let result = services
                .workspace
                .inspect_delete(&request)
                .await
                .map(|payload| {
                    (
                        SessionOutboundMessage::WorkspaceLabelDeleteInspectResponse {
                            payload: Box::new(payload),
                        },
                        Vec::new(),
                    )
                });
            reply_label(
                &services,
                &ctx,
                request.request_id,
                "workspace.label.delete.inspect.request",
                result,
            )
            .await;
        }
        SessionInboundMessage::ArchiveWorkspace {
            workspace_id,
            force,
            request_id,
        } => {
            services.workspace.begin_archive(
                Arc::clone(&services),
                ctx,
                workspace_id,
                request_id,
                ArchiveAction::Archive {
                    force: force.unwrap_or(false),
                },
            );
        }
        SessionInboundMessage::WorkspaceArchiveInspect {
            workspace_ids,
            request_id,
        } => {
            let results = services
                .workspace
                .inspect_archive(&services.agent, &workspace_ids)
                .await;
            ctx.send_session(SessionOutboundMessage::WorkspaceArchiveInspectResponse {
                payload: Box::new(paseo_protocol::WorkspaceArchiveInspectResponsePayload {
                    request_id,
                    results,
                    error: paseo_protocol::RequiredNullable::null(),
                }),
            })
            .await;
        }
        SessionInboundMessage::WorkspaceArchiveUndo {
            workspace_id,
            request_id,
        } => {
            services.workspace.begin_archive(
                Arc::clone(&services),
                ctx,
                workspace_id,
                request_id,
                ArchiveAction::Undo,
            );
        }
        SessionInboundMessage::WorkspacePinSet {
            workspace_id,
            pinned,
            request_id,
        } => {
            services
                .workspace
                .handle_pin_set(&ctx, workspace_id, pinned, request_id)
                .await;
        }
        SessionInboundMessage::ProjectRename(request) => {
            services
                .workspace
                .handle_project_rename(&ctx, *request)
                .await;
        }
        SessionInboundMessage::ProjectRemove(request) => {
            services
                .workspace
                .handle_project_remove(&services, &ctx, *request)
                .await;
        }
        SessionInboundMessage::ProjectIconSet(request) => {
            services
                .workspace
                .handle_project_icon_set(&ctx, *request)
                .await;
        }
        SessionInboundMessage::ProjectIconGet(request) => {
            services
                .workspace
                .handle_project_icon_get(&ctx, *request)
                .await;
        }
        SessionInboundMessage::ProjectIcon(request) => {
            services.workspace.handle_project_icon(&ctx, *request).await;
        }
        SessionInboundMessage::ProjectList { request_id, sync } => {
            services
                .workspace
                .handle_project_list(&ctx, request_id, sync)
                .await;
        }
        SessionInboundMessage::RestartServer {
            request_id,
            reason,
            kill_terminals,
        } => {
            let Some(client_id) = ctx.client_id.get() else {
                return;
            };
            services
                .workspace
                .terminals()
                .keep_on_shutdown(kill_terminals != Some(true));
            ctx.outbound
                .send_frame(
                    OutboundFrame::restart_ack(RestartRequestedAck {
                        status: Default::default(),
                        client_id: client_id.clone(),
                        reason,
                        request_id,
                    }),
                    false,
                )
                .await;
        }
        SessionInboundMessage::DaemonUpdate { request_id } => {
            ctx.send_session(SessionOutboundMessage::DaemonUpdateResponse {
                payload: Box::new(DaemonUpdateResult {
                    request_id,
                    success: false,
                    error: RequiredNullable(Some(
                        "This daemon does not support self-update".to_owned(),
                    )),
                    previous_version: RequiredNullable(Some(env!("CARGO_PKG_VERSION").to_owned())),
                    new_version: RequiredNullable(None),
                }),
            })
            .await;
        }
        SessionInboundMessage::ProviderUsageList { request_id } => {
            handle_provider_usage_list(&services, &ctx, request_id).await;
        }
        SessionInboundMessage::UsageListReports(payload) => {
            handle_usage_list_reports(&services, &ctx, *payload).await;
        }
        SessionInboundMessage::CheckoutStatus { cwd, request_id } => {
            services
                .workspace
                .git()
                .handle_status_request(&ctx, cwd, request_id)
                .await;
        }
        SessionInboundMessage::CheckoutPrStatus { cwd, request_id } => {
            services
                .workspace
                .git()
                .handle_pr_status_request(&ctx, cwd, request_id)
                .await;
        }
        SessionInboundMessage::PullRequestTimeline(payload) => {
            services.workspace.git().handle_pull_request_timeline(&ctx, *payload).await;
        }
        SessionInboundMessage::CheckoutForgeGetCheckDetails(payload) => {
            services.workspace.git().handle_check_details(&ctx, *payload, false).await;
        }
        SessionInboundMessage::CheckoutGithubGetCheckDetails(payload) => {
            services.workspace.git().handle_check_details(&ctx, *payload, true).await;
        }
        SessionInboundMessage::ForgeSearch(payload) => {
            services
                .workspace
                .git()
                .handle_forge_search(&ctx, *payload, false)
                .await;
        }
        SessionInboundMessage::GithubSearch(payload) => {
            services
                .workspace
                .git()
                .handle_forge_search(&ctx, *payload, true)
                .await;
        }
        SessionInboundMessage::CheckoutRefresh { cwd, request_id } => {
            services
                .workspace
                .git()
                .handle_refresh(&ctx, cwd, request_id)
                .await;
        }
        SessionInboundMessage::CheckoutSwitchBranch(payload) => {
            services
                .workspace
                .git()
                .handle_switch(&ctx, *payload, services.workspace.update_publisher())
                .await;
        }
        SessionInboundMessage::StashList(payload) => {
            services
                .workspace
                .git()
                .handle_stash_list(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::CheckoutDiffGet(payload) => {
            services.workspace.git().handle_diff(&ctx, *payload).await;
        }
        SessionInboundMessage::SubscribeCheckoutDiffRequest(payload) => {
            services.workspace.git().subscribe_diff(&ctx, *payload).await;
        }
        SessionInboundMessage::UnsubscribeCheckoutDiffRequest(payload) => {
            services.workspace.git().unsubscribe_diff(&ctx, &payload.subscription_id).await;
        }
        SessionInboundMessage::DiffSubscribe(payload) => {
            services.workspace.git().stream_diff(&ctx, *payload).await;
        }
        SessionInboundMessage::DiffUnsubscribe(payload) => {
            services.workspace.git().unsubscribe_diff(&ctx, &payload.subscription_id).await;
        }
        SessionInboundMessage::StashSave(payload) => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::StashSave(payload), None)
                .await;
        }
        SessionInboundMessage::StashPop(payload) => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::StashPop(payload), None)
                .await;
        }
        SessionInboundMessage::CheckoutDiscardChanges(payload) => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::DiscardChanges(payload), None)
                .await;
        }
        SessionInboundMessage::CheckoutMerge(payload) => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::Merge(payload), None)
                .await;
        }
        SessionInboundMessage::CheckoutMergeFromBase(payload) => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::MergeFromBase(payload), None)
                .await;
        }
        SessionInboundMessage::WorkspaceBaseBranchSet(payload) => {
            services
                .workspace
                .handle_base_branch_set(&ctx, *payload)
                .await;
        }
        SessionInboundMessage::CheckoutPrCreate(payload) => {
            let selection = services
                .agent
                .focused_generation_selection(&ctx, &payload.cwd)
                .await;
            services
                .workspace
                .git()
                .handle_pr_create(&ctx, payload, selection)
                .await;
        }
        SessionInboundMessage::CheckoutPrMerge(payload) => {
            services
                .workspace
                .git()
                .handle_pr_merge(&ctx, payload)
                .await;
        }
        SessionInboundMessage::CheckoutCommit(payload) => {
            let selection = services
                .agent
                .focused_generation_selection(&ctx, &payload.cwd)
                .await;
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::Commit(payload), selection)
                .await;
        }
        SessionInboundMessage::CheckoutPull { cwd, request_id } => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::Pull { cwd, request_id }, None)
                .await;
        }
        SessionInboundMessage::CheckoutPush { cwd, request_id } => {
            services
                .workspace
                .git()
                .handle_mutation(&ctx, CheckoutMutation::Push { cwd, request_id }, None)
                .await;
        }
        SessionInboundMessage::SetAgentMode(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SetMode(payload))
                .await;
        }
        SessionInboundMessage::SetAgentModel(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SetModel(payload))
                .await;
        }
        SessionInboundMessage::SetAgentThinking(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SetThinking(payload))
                .await;
        }
        SessionInboundMessage::SetAgentFeature(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::SetFeature(payload))
                .await;
        }
        SessionInboundMessage::AgentConfigApply(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ConfigApply(payload))
                .await;
        }
        request @ (SessionInboundMessage::AgentSkillsGetStatus { .. }
        | SessionInboundMessage::AgentSkillsReconcile { .. }
        | SessionInboundMessage::AgentSkillsUninstall { .. }
        | SessionInboundMessage::AgentSkillsSaveSelection { .. }
        | SessionInboundMessage::AgentSkillsImportLegacySelection { .. }) => {
            let kind = inbound_message_type(&request);
            let id = paseo_protocol::request_id(&request).unwrap().to_owned();
            match services.agent_skills.handle(request).await {
                Ok(response) => {
                    ctx.send_session(response).await;
                }
                Err(error) => {
                    ctx.send_rpc_error(id, Some(kind.to_owned()), error, None)
                        .await;
                }
            }
        }
        SessionInboundMessage::GetDaemonConfig(payload) => {
            services.daemon_config.get(&ctx, payload.request_id).await;
        }
        // connected hosts
        SessionInboundMessage::HostsList(payload) => {
            services.connected_hosts.list(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsAdd(payload) => {
            services.connected_hosts.add(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsUpdate(payload) => {
            services.connected_hosts.update(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsRemove(payload) => {
            services.connected_hosts.remove(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsRouteOpen(payload) => {
            services.connected_hosts.open_route(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsLinkOpen(payload) => {
            ctx.hosts.open_link(&ctx, services, *payload).await;
        }
        SessionInboundMessage::HostsRouteFrame(payload) => {
            ctx.hosts.frame(&ctx, &payload.route_id, payload.data.into()).await;
        }
        SessionInboundMessage::HostsRouteClose(payload) => {
            ctx.hosts.close(&ctx, *payload).await;
        }
        SessionInboundMessage::HostsLinkAck(payload) => {
            ctx.hosts.ack(*payload);
        }
        request @ (SessionInboundMessage::McpServerGetStatus(_)
        | SessionInboundMessage::McpServerConfigure(_)
        | SessionInboundMessage::McpServerAccessList(_)
        | SessionInboundMessage::McpServerTokensCreate(_)
        | SessionInboundMessage::McpServerCredentialsRevoke(_)
        | SessionInboundMessage::McpServerApprovalsDecide(_)
        | SessionInboundMessage::McpServerApprovalCodesCreate(_)) => {
            Box::pin(services.mcp_server.handle(&ctx, request)).await;
        }
        request @ (SessionInboundMessage::AuthenticationListSources(_)
        | SessionInboundMessage::AuthenticationStart(_)
        | SessionInboundMessage::AuthenticationObserveAttempt(_)
        | SessionInboundMessage::AuthenticationInput(_)
        | SessionInboundMessage::AuthenticationCancel(_)
        | SessionInboundMessage::AuthenticationDisconnect(_)
        | SessionInboundMessage::AuthenticationRevoke(_)) => {
            Box::pin(services.plugin.authentication().handle(&ctx, request)).await;
        }
        // tunnels
        SessionInboundMessage::TunnelProvidersList(payload) => {
            services.workspace.tunnels().providers_list(&ctx, payload.request_id).await;
        }
        SessionInboundMessage::TunnelExposuresList(payload) => {
            services.workspace.tunnels().exposures_list(&ctx, *payload).await;
        }
        SessionInboundMessage::TunnelExposureOpen(payload) => {
            services.workspace.tunnels().exposure_open(&ctx, *payload).await;
        }
        SessionInboundMessage::TunnelExposureClose(payload) => {
            services.workspace.tunnels().exposure_close(&ctx, *payload).await;
        }
        SessionInboundMessage::WorkspaceScriptTunnelOpen(payload) => {
            services.workspace.handle_workspace_script_tunnel_open(&ctx, *payload).await;
        }
        SessionInboundMessage::WorkspaceScriptTunnelClose(payload) => {
            services.workspace.handle_workspace_script_tunnel_close(&ctx, *payload).await;
        }
        SessionInboundMessage::NetworkTunnelCreateTicket(payload) => {
            services
                .network
                .issue(&ctx, &services.password, payload.request_id)
                .await;
        }
        SessionInboundMessage::DaemonTailscaleSet(payload) => {
            services.network.set(&services, &ctx, *payload).await;
        }

        SessionInboundMessage::SetDaemonConfig(payload) => {
            let removed = payload.config["removeProviders"].as_array();
            let removed = removed.into_iter().flatten();
            let removed: Vec<_> = removed
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect();
            let applied = services
                .daemon_config
                .set(&ctx, payload.request_id, payload.config, &services.plugin)
                .await;
            if applied {
                services.agent.providers_configured(removed).await;
            }
        }
        SessionInboundMessage::DaemonConfigReload(payload) => {
            // Revocation may tear down the request task. Keep the whole reload
            // alive through reconciliation and publication.
            tokio::spawn(async move {
                let applied = services
                    .daemon_config
                    .reload(&ctx, payload.request_id, &services)
                    .await;
                // What a refused file no longer lists is still in use.
                if applied {
                    services.agent.providers_configured(Vec::new()).await;
                }
            })
            .await
            .expect("reload task panicked");
        }
        SessionInboundMessage::DaemonGetPairingOffer(payload) => {
            use paseo_protocol::OptionalNullable;
            match services.pairing_offer() {
                Ok(link) => {
                    let link = link.unwrap_or_default();
                    ctx.send_session(SessionOutboundMessage::DaemonGetPairingOfferResponse {
                        payload: Box::new(paseo_protocol::DaemonGetPairingOfferResponsePayload {
                            request_id: payload.request_id,
                            qr: paseo_relay::terminal_qr(&link)
                                .filter(|_| !link.is_empty())
                                .map_or(OptionalNullable::Null, OptionalNullable::Value),
                            relay_enabled: !link.is_empty(),
                            url: link,
                            extra: Default::default(),
                        }),
                    })
                    .await;
                }
                Err(error) => {
                    let request_type = Some("daemon.get_pairing_offer.request".to_owned());
                    ctx.send_rpc_error(payload.request_id, request_type, error, None)
                        .await;
                }
            }
        }
        SessionInboundMessage::DaemonGetStatus(payload) => {
            use paseo_protocol::{DaemonGetStatusResponsePayload, OptionalNullable};
            let info = services.server_info();
            let providers = if payload.include_providers == Some(false) {
                Vec::new()
            } else {
                services.agent.status_providers().await
            };
            let (tailscale, extras) = services.network.status(&services, &ctx).await;
            #[cfg(unix)]
            let unconfirmed = Some(serde_json::json!(
                services.workspace.terminals().unconfirmed().await
            ));
            #[cfg(not(unix))]
            let unconfirmed = None;
            ctx.send_session(SessionOutboundMessage::DaemonGetStatusResponse {
                payload: Box::new(DaemonGetStatusResponsePayload {
                    request_id: payload.request_id,
                    server_id: info.server_id.as_str().to_owned(),
                    version: info
                        .version
                        .clone()
                        .map_or(OptionalNullable::Null, OptionalNullable::Value),
                    pid: std::process::id(),
                    node_path: std::env::current_exe()
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    started_at: OptionalNullable::Value(services.started_at().to_owned()),
                    listen: RequiredNullable(Some(services.bound_listen().to_string())),
                    providers,
                    tailscale: Some(serde_json::json!(tailscale)),
                    extra_listeners: Some(serde_json::json!(extras)),
                    terminal_cleanup_unconfirmed: unconfirmed,
                    terminals_unavailable: None,
                    password_configured: Some(services.password.configured().into()),
                    password_managed_by_env: Some(services.password.managed_by_env().into()),
                    relay: Some(
                        services
                            .daemon_config
                            .relay()
                            .map_or(serde_json::Value::Null, |relay| relay.status()),
                    ),
                }),
            })
            .await;
        }
        SessionInboundMessage::ShutdownServer(payload) => {
            if services.server_info().desktop_managed == Some(true) {
                ctx.send_handler_error(
                    payload.request_id,
                    "shutdown_server_request",
                    "this daemon runs inside the Paseo.rs desktop app; quit the app to stop it",
                ).await;
                return;
            }
            let Some(client_id) = ctx.client_id.get() else {
                return;
            };
            services
                .workspace
                .terminals()
                .keep_on_shutdown(payload.keep_terminals == Some(true));
            ctx.outbound
                .send_frame(
                    OutboundFrame::shutdown_ack(paseo_protocol::ShutdownRequestedAck {
                        status: Default::default(),
                        client_id: client_id.clone(),
                        request_id: payload.request_id,
                    }),
                    false,
                )
                .await;
        }
        SessionInboundMessage::ListProviderFeatures(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ListProviderFeatures(payload))
                .await;
        }
        SessionInboundMessage::ListAvailableProviders(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ListAvailableProviders(payload))
                .await;
        }
        SessionInboundMessage::RefreshProvidersSnapshot(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::RefreshProvidersSnapshot(payload))
                .await;
        }
        SessionInboundMessage::GetProvidersSnapshot(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ProvidersSnapshot(payload))
                .await;
        }
        SessionInboundMessage::ProviderControlsList(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ProviderControls(payload))
                .await;
        }
        SessionInboundMessage::ProviderDiagnostic(request) => {
            match services
                .provider_installation
                .diagnostic(&services.agent, &request.provider)
                .await
            {
                Ok(diagnostic) => {
                    ctx.send_session(SessionOutboundMessage::ProviderDiagnosticResponse {
                        payload: Box::new(paseo_protocol::ProviderDiagnosticResponsePayload {
                            provider: request.provider,
                            request_id: request.request_id,
                            diagnostic,
                        }),
                    })
                    .await;
                }
                Err(error) => {
                    ctx.send_rpc_error(
                        request.request_id,
                        Some("provider_diagnostic_request".to_owned()),
                        format!("Failed to get provider diagnostic: {error}"),
                        Some("provider_diagnostic_failed".to_owned()),
                    )
                    .await;
                }
            }
        }
        SessionInboundMessage::ProviderInstallationInspect(request) => {
            let result = services
                .provider_installation
                .inspect(
                    &services.agent,
                    &request.provider,
                    request.refresh.unwrap_or_default(),
                )
                .await;
            let (installation, error) = installation_result(result);
            ctx.send_session(
                SessionOutboundMessage::ProviderInstallationInspectResponse {
                    payload: Box::new(paseo_protocol::ProviderInstallationInspectResponsePayload {
                        provider: request.provider,
                        request_id: request.request_id,
                        installation,
                        error,
                    }),
                },
            )
            .await;
        }
        SessionInboundMessage::ProviderInstallationCheckUpdates(request) => {
            let result = services
                .provider_installation
                .check_updates(
                    &services.agent,
                    &request.provider,
                    request.refresh.unwrap_or_default(),
                )
                .await;
            let (update_check, error) = installation_result(result);
            ctx.send_session(
                SessionOutboundMessage::ProviderInstallationCheckUpdatesResponse {
                    payload: Box::new(
                        paseo_protocol::ProviderInstallationCheckUpdatesResponsePayload {
                            provider: request.provider,
                            request_id: request.request_id,
                            update_check,
                            error,
                        },
                    ),
                },
            )
            .await;
        }
        SessionInboundMessage::ProviderInstanceSecretsSet(request) => {
            let result = services
                .agent
                .set_instance_secrets(&request.provider, request.secrets)
                .await;
            let (secret_status, error) = installation_result(result.map(Some));
            ctx.send_session(SessionOutboundMessage::ProviderInstanceSecretsSetResponse {
                payload: Box::new(paseo_protocol::ProviderInstanceSecretsSetResponsePayload {
                    provider: request.provider,
                    secret_status,
                    error,
                    request_id: request.request_id,
                }),
            })
            .await;
        }
        SessionInboundMessage::ProviderInstallationUpdate(request) => {
            let result = services
                .provider_installation
                .update(&services.agent, &request.provider)
                .await;
            let (update, error) = installation_result(result);
            ctx.send_session(SessionOutboundMessage::ProviderInstallationUpdateResponse {
                payload: Box::new(paseo_protocol::ProviderInstallationUpdateResponsePayload {
                    provider: request.provider,
                    request_id: request.request_id,
                    update,
                    error,
                }),
            })
            .await;
        }
        SessionInboundMessage::ProviderInstallationUpdateSubscribe(request) => {
            services
                .provider_installation
                .subscribe(&ctx, *request)
                .await;
        }
        SessionInboundMessage::ListProviderModels(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ListModels(payload))
                .await;
        }
        SessionInboundMessage::ListProviderModes(payload) => {
            services
                .agent
                .handle(&ctx, AgentRequest::ListModes(payload))
                .await;
        }
        SessionInboundMessage::Diagnostics { request_id } => {
            let diagnostic = services.diagnostics().await;
            ctx.send_session(SessionOutboundMessage::DiagnosticsResponse {
                payload: Box::new(paseo_protocol::DiagnosticsResponsePayload {
                    request_id,
                    diagnostic,
                    extra: Default::default(),
                }),
            })
            .await;
        }
        SessionInboundMessage::DirectorySuggestions(request) => {
            let root = request.cwd.clone();
            let mut payload =
                crate::services::suggestions::handle(services.paseo_home.clone(), *request).await;
            if let Some(guard) = ctx.scope().filter(|guard| guard.limits()) {
                guard.suggestions(root, &mut payload).await;
            }
            ctx.send_session(SessionOutboundMessage::DirectorySuggestionsResponse {
                payload: Box::new(payload),
            })
            .await;
        }
        SessionInboundMessage::FsFileSubscribe(request) => {
            crate::services::fs_watch::subscribe(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsFileUnsubscribe(request) => {
            crate::services::fs_watch::unsubscribe(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsFileWrite(request) => {
            crate::services::fs_entries::write(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsEntryCreate(request) => {
            crate::services::fs_entries::create(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsEntryRename(request) => {
            crate::services::fs_entries::rename(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsEntryDuplicate(request) => {
            crate::services::fs_entries::duplicate(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FsEntryDelete(request) => {
            crate::services::fs_entries::delete(&ctx, &services, *request).await;
        }
        SessionInboundMessage::FileDownloadToken(request) => {
            crate::services::file_download::token(&ctx, &services, *request).await;
        }
        SessionInboundMessage::DaemonClientsListRequest(request) => {
            let access = &services.password.access;
            services.clients.list(&ctx, access, *request).await;
        }
        SessionInboundMessage::AccessStatusGet(_)
        | SessionInboundMessage::AccessPolicySet(_)
        | SessionInboundMessage::AccessAccountsList(_)
        | SessionInboundMessage::AccessAccountUpdate(_)
        | SessionInboundMessage::AccessAccountAvatarSet(_)
        | SessionInboundMessage::AccessAccountAvatarGet(_)
        | SessionInboundMessage::AccessAccountRevoke(_)
        | SessionInboundMessage::AccessAccountUpsertExternal(_)
        | SessionInboundMessage::AccessCredentialRevoke(_)
        | SessionInboundMessage::AccessInvitationCreate(_)
        | SessionInboundMessage::AccessInvitationList(_)
        | SessionInboundMessage::AccessInvitationRevoke(_)
        | SessionInboundMessage::AccessSessionEvict(_)
        | SessionInboundMessage::AccessSessionSetScope(_) => {
            crate::services::access::session::handle(&ctx, &services, message).await;
        }
        SessionInboundMessage::HubConnect(_)
        | SessionInboundMessage::HubGetStatus(_)
        | SessionInboundMessage::HubDisconnect(_)
        | SessionInboundMessage::HubPermissionsUpdate(_) => {
            Box::pin(crate::services::hub::handle(&ctx, &services, message)).await;
        }
        SessionInboundMessage::HubExecutionAgentCreate(_)
        | SessionInboundMessage::HubExecutionAgentValidate(_)
        | SessionInboundMessage::HubExecutionControl(_) => {
            crate::services::hub::executions::handle(&ctx, &services, message).await;
        }
        SessionInboundMessage::DaemonAuthPasswordSetRequest(request) => {
            crate::services::password::set(&ctx, &services, *request).await;
        }
        // v0.20.3 still authorizes these removed RPCs, then returns without replying.
        SessionInboundMessage::ChatCreate(_)
        | SessionInboundMessage::ChatList(_)
        | SessionInboundMessage::ChatInspect(_)
        | SessionInboundMessage::ChatDelete(_)
        | SessionInboundMessage::ChatPost(_)
        | SessionInboundMessage::ChatRead(_)
        | SessionInboundMessage::ChatWait(_)
        | SessionInboundMessage::LoopRun(_)
        | SessionInboundMessage::LoopList(_)
        | SessionInboundMessage::LoopInspect(_)
        | SessionInboundMessage::LoopLogs(_)
        | SessionInboundMessage::LoopStop(_) => {}
        SessionInboundMessage::ScheduleList(request) => {
            crate::services::schedule::list(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleCreate(request) => {
            crate::services::schedule::create(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleInspect(request) => {
            crate::services::schedule::inspect(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleLogs(request) => {
            crate::services::schedule::logs(&ctx, &services, *request).await;
        }
        SessionInboundMessage::SchedulePause(request) => {
            crate::services::schedule::pause(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleResume(request) => {
            crate::services::schedule::resume(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleDelete(request) => {
            crate::services::schedule::delete(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ScheduleRunOnce(request) => {
            // Poll first even on an already closed socket: dispatch spawns
            // the schedule execution before its first suspension. Only the
            // wait for that potentially unbounded turn belongs to the RPC.
            let mut disconnect = ctx.disconnect_watch();
            tokio::select! {
                biased;
                () = crate::services::schedule::run_once(&ctx, &services, *request) => {},
                _ = disconnect.wait_for(|closed| *closed) => {},
            }
        }
        SessionInboundMessage::ScheduleUpdate(request) => {
            crate::services::schedule::update(&ctx, &services, *request).await;
        }
        SessionInboundMessage::ListCommands(request) => {
            let result = services.agent.list_commands(&request).await;
            let (commands, error) = match result {
                Ok(commands) => (commands, None),
                Err(err) => (vec![], Some(err)),
            };
            let payload = paseo_protocol::ListCommandsResponse {
                request_id: request.request_id,
                agent_id: request.agent_id,
                commands,
                error: error.into(),
            };
            ctx.send_session(SessionOutboundMessage::ListCommandsResponse {
                payload: Box::new(payload),
            })
            .await;
        }
        SessionInboundMessage::FileExplorer(request) => {
            if let Some(payload) = crate::services::file_explorer::handle(
                services.paseo_home.clone(), *request, ctx.outbound(),
            ).await {
                ctx.send_session(SessionOutboundMessage::FileExplorerResponse {
                    payload: Box::new(payload),
                })
                .await;
            }
        }
        SessionInboundMessage::ListProviderSubagents {
            request_id,
            parent_agent_id,
        } => {
            ctx.send_session(
                services
                    .agent
                    .list_children(request_id, parent_agent_id)
                    .await,
            )
            .await;
        }
        SessionInboundMessage::FetchProviderSubagentTimeline {
            request_id,
            parent_agent_id,
            subagent_id,
            direction,
            cursor,
            limit,
        } => {
            ctx.send_session(
                services
                    .agent
                    .child_timeline(
                        request_id,
                        parent_agent_id,
                        subagent_id,
                        direction,
                        cursor,
                        limit,
                    )
                    .await,
            )
            .await;
        }
        SessionInboundMessage::DetachAgent {
            request_id,
            agent_id,
        } => {
            ctx.send_session(services.agent.detach(request_id, agent_id).await)
                .await;
        }
        SessionInboundMessage::ListBackgroundWork {
            request_id,
            agent_id,
        } => {
            services
                .agent
                .handle_list_background_work(&ctx, request_id, agent_id)
                .await
        }
        SessionInboundMessage::StopBackgroundWork {
            request_id,
            agent_id,
            item_id,
            stop_token,
        } => {
            services
                .agent
                .handle_stop_background_work(&ctx, request_id, agent_id, item_id, stop_token)
                .await
        }
        // An authorized upload is begun by the connection's read loop, ahead of its frames.
        SessionInboundMessage::FileUpload(_) => {}
    }
}

async fn reply_label(
    services: &DaemonServices,
    ctx: &SessionContext,
    request_id: String,
    request_type: &str,
    result: Result<(SessionOutboundMessage, Vec<String>), (&str, String)>,
) {
    match result {
        Ok((response, ids)) => {
            // The catalog has already sent the label journal event.
            let publisher = services.workspace.update_publisher();
            for id in ids {
                // Label changes only need the cached Git snapshot.
                publisher.publish_agent_status(&id).await;
            }
            ctx.send_session(response).await;
        }
        Err((code, message)) => {
            ctx.send_rpc_error(
                request_id,
                Some(request_type.into()),
                message,
                Some(code.into()),
            )
            .await;
        }
    }
}

/// Reads the usage of the host's logins and plugins, and ends `reports` after the last one.
async fn list_usage_reports(
    services: &DaemonServices,
    report_ids: Option<&[String]>,
    agent: Option<&str>,
    force: bool,
    reports: tokio::sync::mpsc::UnboundedSender<paseo_protocol::UsageReportEntry>,
) -> Result<(), String> {
    let (outcome, ()) = tokio::join!(
        services
            .usage
            .list_reports(&services.agent, report_ids, agent, force, |report| {
                let _ = reports.send(report);
            }),
        services
            .plugin_usage
            .list_reports(report_ids, agent, force, |report| {
                let _ = reports.send(report);
            }),
    );
    outcome
}

/// Upstream `UsageSession.handleLegacyList`: the reports as clients read them before usage
/// sources.
async fn handle_provider_usage_list(
    services: &DaemonServices,
    ctx: &SessionContext,
    request_id: String,
) {
    let (sender, mut resolved) = tokio::sync::mpsc::unbounded_channel();
    let error = match list_usage_reports(services, None, None, false, sender).await {
        Ok(()) => {
            let reports = std::iter::from_fn(|| resolved.try_recv().ok()).collect();
            let usage = crate::services::plugin::legacy_provider_usage(request_id.clone(), reports);
            match serde_json::from_value(usage) {
                Ok(payload) => {
                    ctx.send_session(SessionOutboundMessage::ProviderUsageListResponse {
                        payload: Box::new(payload),
                    })
                    .await;
                    return;
                }
                Err(error) => format!("Failed to list provider usage: {error}"),
            }
        }
        Err(error) if error == crate::services::usage::USAGE_OFF_MESSAGE => error,
        Err(error) => format!("Failed to list provider usage: {error}"),
    };
    ctx.send_rpc_error(
        request_id,
        Some("provider.usage.list.request".into()),
        error,
        Some("provider_usage_list_failed".into()),
    )
    .await;
}

/// Upstream `UsageSession.handleListReports`: one `usage.list_reports.update`
/// per report, then the response (with the failure as `error`).
async fn handle_usage_list_reports(
    services: &DaemonServices,
    ctx: &SessionContext,
    payload: UsageListReportsRequestPayload,
) {
    let (reports, mut resolved) = tokio::sync::mpsc::unbounded_channel();
    let list = list_usage_reports(
        services,
        payload.report_ids.as_deref(),
        payload.agent_id.as_deref(),
        payload.force_refresh == Some(true),
        reports,
    );
    let send = async {
        while let Some(report) = resolved.recv().await {
            ctx.send_session(SessionOutboundMessage::UsageListReportsUpdate {
                payload: Box::new(UsageListReportsUpdatePayload {
                    request_id: payload.request_id.clone(),
                    report: Box::new(report),
                }),
            })
            .await;
        }
    };
    let (outcome, ()) = tokio::join!(list, send);
    ctx.send_session(SessionOutboundMessage::UsageListReportsResponse {
        payload: Box::new(UsageListReportsResponsePayload {
            request_id: payload.request_id,
            error: RequiredNullable::from(outcome.err()),
        }),
    })
    .await;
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

#[cfg(test)]
mod subscription_ownership_tests {
    use super::*;

    fn test_context(modern: bool) -> SessionContext {
        let (_disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, _frames) = outbound_channel(4, disconnect_rx.clone());
        let ctx = SessionContext::new(1, outbound, disconnect_rx);
        ctx.set_owned_subscriptions(modern);
        ctx
    }

    #[tokio::test]
    async fn a_session_loses_the_subscriptions_it_may_not_have() {
        use DaemonPermission::{AccessManage, DaemonRead, WorkspaceRead};
        let (_disconnect, signal) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, signal.clone());
        let ctx = SessionContext::new(1, outbound, signal);
        ctx.set_owned_subscriptions(true);
        let all = vec![AccessManage, DaemonRead, WorkspaceRead];
        ctx.set_effective_permissions(all);
        let mut opened = Vec::new();
        for (family, permission) in [(PLUGIN_RPC, AccessManage), ("terminal", WorkspaceRead)] {
            let ids = ctx.begin_subscription("open", None).unwrap();
            ctx.register_subscription(family, ids.clone(), noop_release());
            let needs = Needs {
                permissions: vec![permission],
                place: None,
            };
            ctx.hold_subscription_to(&ids.id, needs);
            opened.push(ids.id);
        }
        ctx.release_disallowed().await;
        ctx.grant().unwrap().set_account(vec![WorkspaceRead]);
        assert_eq!(ctx.permissions(), [WorkspaceRead]);
        ctx.release_disallowed().await;
        let Some(OutboundFrame::Text(closed)) = frames.recv().await else {
            panic!("expected a frame");
        };
        let closed: serde_json::Value = serde_json::from_str(&closed).unwrap();
        assert_eq!(closed["message"]["type"], "plugin.rpc.closed", "{closed}");
        assert_eq!(closed["message"]["payload"]["subscriptionId"], opened[0]);
        assert!(ctx.take_subscription_release(&opened[0]).is_none());
        assert!(ctx.take_subscription_release(&opened[1]).is_some());
    }

    fn noop_release() -> SubscriptionReleaseHandle {
        Box::new(|| -> SubscriptionReleaseFuture { Box::pin(async {}) })
    }

    #[tokio::test]
    async fn request_disconnect_rejects_blocked_and_late_replies() {
        let (disconnect, signal) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(1, signal);
        assert!(outbound.send_text("full".into()).await);
        let blocked = outbound.send_text("blocked".into());
        tokio::pin!(blocked);
        assert!(futures_util::poll!(&mut blocked).is_pending());

        disconnect.send_replace(true);
        assert_eq!(
            futures_util::poll!(&mut blocked),
            std::task::Poll::Ready(false)
        );
        frames.try_recv().unwrap();
        assert!(!outbound.send_text("late".into()).await);
        assert!(frames.is_empty());
    }

    #[tokio::test]
    async fn request_disconnect_prevents_late_browser_host_publication() {
        let (disconnect, signal) = watch::channel(false);
        let (outbound, _frames) = outbound_channel(1, signal.clone());
        let ctx = SessionContext::new(1, outbound, signal);
        let ids = ctx.begin_subscription("register", None).unwrap();
        disconnect.send_replace(true);
        ctx.release_browser_hosts().await;
        let displaced =
            ctx.register_subscription_with_publish(BROWSER_HOST, ids, noop_release(), || {
                panic!("published a browser host after disconnect")
            });
        assert_eq!(displaced.len(), 1);
        assert!(ctx.browser_host_ids().is_empty());
    }

    #[test]
    fn explorer_and_schedule_permissions_are_scoped_per_operation() {
        use DaemonPermission::{AutomationManage, WorkspaceRead, WorkspaceWrite};
        for (expected, names) in [
            (
                WorkspaceRead,
                &[
                    "file_explorer_request",
                    "fs.file.subscribe.request",
                    "fs.file.unsubscribe.request",
                    "file_download_token_request",
                ][..],
            ),
            (
                WorkspaceWrite,
                &[
                    "fs.file.write.request",
                    "fs.entry.create.request",
                    "fs.entry.rename.request",
                    "fs.entry.duplicate.request",
                    "fs.entry.delete.request",
                ],
            ),
            (
                AutomationManage,
                &[
                    "schedule/list",
                    "schedule/create",
                    "schedule/inspect",
                    "schedule/logs",
                    "schedule/pause",
                    "schedule/resume",
                    "schedule/delete",
                    "schedule/run-once",
                    "schedule/update",
                ],
            ),
        ] {
            for &name in names {
                let request = serde_json::from_value::<SessionInboundMessage>(serde_json::json!({
                    "type":name,"requestId":"r","cwd":"/","mode":"list","path":"a",
                    "parentPath":".","kind":"file","name":"b","subscriptionId":"s",
                    "content":"x","expectedModifiedAt":"now","scheduleId":"s","prompt":"p",
                    "cadence":{"type":"every","everyMs":1000},"target":{"type":"agent","agentId":"00000000-0000-4000-8000-000000000001"}
                })).unwrap();
                assert_eq!(inbound_message_type(&request), name);
                for permission in [WorkspaceRead, WorkspaceWrite, AutomationManage] {
                    let ctx = test_context(true);
                    let allowed = permission == expected;
                    ctx.set_effective_permissions(vec![permission]);
                    assert_eq!(ctx.allows_inbound(&request), allowed, "{name}");
                }
            }
        }
    }

    #[test]
    fn provider_work_permissions_are_scoped_per_operation() {
        let scoped = |permission| {
            let ctx = test_context(true);
            ctx.set_effective_permissions(vec![permission]);
            ctx
        };
        let hub = scoped(DaemonPermission::HubExecute);
        let reader = scoped(DaemonPermission::WorkspaceRead);
        let writer = scoped(DaemonPermission::WorkspaceWrite);
        for request in [
            SessionInboundMessage::ListProviderSubagents {
                request_id: "list".into(),
                parent_agent_id: "a".into(),
            },
            SessionInboundMessage::FetchProviderSubagentTimeline {
                request_id: "timeline".into(),
                parent_agent_id: "a".into(),
                subagent_id: "b".into(),
                direction: None,
                cursor: None,
                limit: None,
            },
            SessionInboundMessage::ListBackgroundWork {
                request_id: "background".into(),
                agent_id: "a".into(),
            },
        ] {
            assert!(reader.allows_inbound(&request));
            assert!(!hub.allows_inbound(&request));
        }
        let detach = SessionInboundMessage::DetachAgent {
            request_id: "detach".into(),
            agent_id: "a".into(),
        };
        assert!(writer.allows_inbound(&detach));
        assert!(!reader.allows_inbound(&detach));
        assert!(!hub.allows_inbound(&detach));
        let stop = SessionInboundMessage::StopBackgroundWork {
            request_id: "stop".into(),
            agent_id: "a".into(),
            item_id: "i".into(),
            stop_token: "t".into(),
        };
        assert!(writer.allows_inbound(&stop));
        assert!(hub.allows_inbound(&stop));
        assert!(!reader.allows_inbound(&stop));
    }

    #[tokio::test]
    async fn reversed_legacy_registration_cleans_up_only_the_older_request() {
        let ctx = test_context(false);
        for family in ["agents", "workspaces"] {
            let earlier = ctx.for_request(1);
            let later = ctx.for_request(2);
            let new = later.begin_subscription("new", None).unwrap();
            assert!(
                later
                    .register_subscription(family, new.clone(), noop_release())
                    .is_empty()
            );
            let old = earlier.begin_subscription("old", None).unwrap();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let cleanup: SubscriptionReleaseHandle = Box::new(move || {
                Box::pin(async move {
                    tx.send(()).unwrap();
                })
            });
            for release in
                earlier.register_subscription_with_publish(family, old.clone(), cleanup, || {
                    panic!("published stale subscription")
                })
            {
                release().await;
            }
            rx.try_recv().expect("the stale owner was cleaned up");
            assert!(ctx.take_subscription_release(&old.id).is_none());
            assert!(ctx.take_subscription_release(&new.id).is_some());
            assert_eq!(
                earlier
                    .register_subscription(family, old, noop_release())
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn blocked_recipient_cannot_delay_a_tagged_frame_past_release_ack() {
        let (_tx, disconnect) = watch::channel(false);
        let (slow, mut blocked) = outbound_channel(1, disconnect.clone());
        assert!(slow.send_text("full".into()).await);
        let (outbound, mut frames) = outbound_channel(4, disconnect.clone());
        let ctx = SessionContext::new(2, outbound, disconnect);
        ctx.set_owned_subscriptions(true);
        let ids = ctx.begin_subscription("subscribe", None).unwrap();
        let release = ctx.timeline_subscription_release(ids.id.clone());
        assert!(
            ctx.register_subscription_with_publish("timelines", ids.clone(), release, || ctx
                .add_timeline_subscription(&ids, BTreeSet::from(["agent".into()])))
                .is_empty()
        );
        let deliveries = ctx.timeline_subscriptions_for("agent");
        assert_eq!(deliveries.len(), 1);
        let delivery = async {
            assert!(slow.send_text("first".into()).await);
            for (sender, tag) in deliveries {
                sender
                    .send_text(serde_json::json!({"subscriptionId": tag}).to_string())
                    .await;
            }
        };
        tokio::pin!(delivery);
        assert!(futures_util::poll!(&mut delivery).is_pending());
        ctx.release_subscription("release".into(), ids.id.clone())
            .await;
        let Ok(OutboundFrame::Text(ack)) = frames.try_recv() else {
            panic!("missing ack")
        };
        assert!(ack.contains("release") && ack.contains(&ids.id));
        blocked.recv().await.unwrap();
        delivery.await;
        assert!(matches!(
            frames.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn modern_sources_get_host_assigned_ids_only() {
        let ctx = test_context(true);
        assert_eq!(
            ctx.begin_subscription("req-1", Some("chosen")),
            Err(SUBSCRIPTION_IDS_ARE_HOST_ASSIGNED)
        );
        assert_eq!(
            ctx.begin_subscription("", None),
            Err(OWNED_SUBSCRIPTION_REQUIRES_REQUEST_ID)
        );
        let ids = ctx
            .begin_subscription("req-1", None)
            .expect("modern subscription begins");
        assert_eq!(ids.id, ids.response_id);
        assert!(uuid::Uuid::parse_str(&ids.id).is_ok());
    }

    #[test]
    fn legacy_sources_keep_requested_ids_and_one_subscription_per_slot() {
        let ctx = test_context(false);
        let first = ctx
            .begin_subscription("req-1", Some(" legacy:a "))
            .expect("legacy subscription begins");
        assert_eq!(first.response_id, "legacy:a");
        assert_ne!(first.id, first.response_id);
        let blank = ctx
            .begin_subscription("", Some("  "))
            .expect("legacy sources need no request id");
        assert_eq!(blank.id, blank.response_id);

        assert!(
            ctx.register_subscription("workspaces", first.clone(), noop_release())
                .is_empty()
        );
        assert!(
            ctx.register_subscription("agents", blank, noop_release())
                .is_empty()
        );
        let second = ctx
            .begin_subscription("req-2", Some("legacy:b"))
            .expect("legacy subscription begins");
        assert_eq!(
            ctx.register_subscription("workspaces", second, noop_release())
                .len(),
            1,
            "a legacy source's earlier subscription in the same slot is displaced"
        );
        assert!(ctx.take_subscription_release(&first.id).is_none());
        assert!(
            ctx.take_subscription_release("legacy:b").is_some(),
            "legacy sources release by the id they requested"
        );
    }

    #[test]
    fn modern_sources_keep_concurrent_subscriptions_and_release_by_host_id() {
        let ctx = test_context(true);
        let first = ctx.begin_subscription("req-1", None).expect("begins");
        let second = ctx.begin_subscription("req-2", None).expect("begins");
        assert!(
            ctx.register_subscription("workspaces", first.clone(), noop_release())
                .is_empty()
        );
        assert!(
            ctx.register_subscription("workspaces", second.clone(), noop_release())
                .is_empty()
        );
        assert!(ctx.take_subscription_release(&first.id).is_some());
        assert!(ctx.take_subscription_release(&second.response_id).is_some());
    }
}

#[cfg(test)]
mod outbound_queue_tests {
    use super::*;

    #[tokio::test]
    async fn byte_limited_queue_fails_connection_on_overflow_and_rejects_later_sends() {
        let (_disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_connection_channel(16, disconnect_rx);
        assert!(outbound.send_text("0123456789".into()).await);
        assert!(outbound.send_text("012345".into()).await);
        // The next frame would take the queued bytes past 16: the connection
        // fails instead of dropping or blocking the sender.
        assert!(!outbound.send_text("x".into()).await);
        assert!(frames.state.is_failed());
        assert!(!outbound.send_text("x".into()).await);
        assert!(!outbound.send_close(1000, "bye").await);
        assert!(!outbound.close_was_queued());

        let mut queued = 0;
        while let Ok(frame) = frames.frames.try_recv() {
            assert!(matches!(frame, OutboundFrame::Text(_)));
            queued += 1;
        }
        assert_eq!(queued, 2, "the rejected frame is not queued");
    }

    #[tokio::test]
    async fn byte_limited_queue_releases_bytes_when_writer_finishes_a_frame() {
        let (_disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_connection_channel(10, disconnect_rx);
        assert!(outbound.send_text("0123456789".into()).await);
        let frame = frames.frames.try_recv().expect("first frame is queued");
        frames.release(frame.byte_len());
        assert!(!frames.state.is_failed());
        assert!(outbound.send_text("abcdefghij".into()).await);
        let frame = frames.frames.try_recv().expect("second frame is queued");
        assert_eq!(frame.byte_len(), 10);
    }

    #[tokio::test]
    async fn byte_limited_queue_does_not_drop_frames_at_the_old_count_capacity() {
        let (_disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_connection_channel(1024, disconnect_rx);
        for index in 0..300 {
            assert!(outbound.send_text("x".into()).await, "frame {index}");
        }
        let mut queued = 0;
        while frames.frames.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, 300);
        assert!(!frames.state.is_failed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serialize_other_status(payload: paseo_protocol::OtherStatusPayload) -> String {
        let message = WSOutboundMessage::Session {
            message: SessionOutboundMessage::OtherStatus {
                payload: Box::new(payload),
            },
        };
        encode_ws_outbound(&message).expect("test acknowledgement serializes")
    }

    #[test]
    fn acknowledgement_byte_len_matches_serialized_escaped_payload() {
        let client_id = "client\"\\\n\u{0001}".to_owned();
        let request_id = "request\t\"\\\u{001f}".to_owned();
        let reason = Some("restart \"quoted\" \\ path\n\u{0007}".to_owned());

        let restart_ack = RestartRequestedAck {
            status: Default::default(),
            client_id: client_id.clone(),
            reason: reason.clone(),
            request_id: request_id.clone(),
        };
        let expected = serialize_other_status(restart_ack.clone().into());
        assert!(expected.contains("\\\""));
        assert!(expected.contains("\\\\"));
        let frame = OutboundFrame::restart_ack(restart_ack);
        assert_eq!(frame.byte_len(), expected.len());
        match frame {
            OutboundFrame::RestartAck { text, reason: got } => {
                assert_eq!(text, expected);
                assert_eq!(got, reason);
            }
            other => panic!("expected restart ack, got {other:?}"),
        }

        let shutdown_ack = paseo_protocol::ShutdownRequestedAck {
            status: Default::default(),
            client_id,
            request_id,
        };
        let expected = serialize_other_status(shutdown_ack.clone().into());
        assert!(expected.contains("\\\""));
        assert!(expected.contains("\\\\"));
        let frame = OutboundFrame::shutdown_ack(shutdown_ack);
        assert_eq!(frame.byte_len(), expected.len());
        match frame {
            OutboundFrame::ShutdownAck(text) => assert_eq!(text, expected),
            other => panic!("expected shutdown ack, got {other:?}"),
        }
    }
}
