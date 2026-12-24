use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

mod diffs;
mod file_bytes;
pub use file_bytes::FileBytes;
mod shared;
pub use shared::SharedDaemonConnection;
mod terminals;
pub use terminals::{
    CreateTerminalOptions, ObservedTerminals, TerminalStreamChunk, TerminalStreamEvent,
    TerminalStreamRouter,
};
mod transport;
use crate::transport::DaemonWebSocket;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use paseo_core::device_key::DeviceKey;
use paseo_core::{
    NativePidLockSystem, PidLockSystem, ensure_private_directory, write_new_private_file_atomic,
};
use paseo_protocol::binary_frames::{PluginFrame, decode_plugin_frame, diff_frame_slot};
use paseo_protocol::frame_transport::{
    FrameDecoder, FrameEncoder, FrameTransportConfig, LogicalMessage, WireFrame,
    select_frame_codec, supported_frame_codecs,
};
use paseo_protocol::{
    AGENT_FORK_CONTEXT_CURSOR_FEATURE, AGENT_FORK_CONTEXT_FEATURE, AGENT_MESSAGE_QUEUE_FEATURE,
    ActiveTurnBehavior, AgentCreateFailedStatusPayload, AgentIds, AgentQueuePromoteResponsePayload,
    AgentQueueSyncResponsePayload, AgentQueueWithdrawResponsePayload, AgentResumedStatusPayload,
    AgentRewindMode, AgentRewindResponsePayload, AgentSnapshot, AgentTimelineCursor,
    AgentTimelineDirection, ClearAgentAttentionResponsePayload, ClientHeartbeatPayload, ClientType,
    DaemonUpdatePhase, DaemonUpdateResult, FetchRecentProviderSessionsOptions,
    FetchRecentProviderSessionsResponsePayload, FileBeginMetadata, FileTransferEncodeError,
    FileTransferEncoding, FileUploadRequestPayload, HelloCapabilities, HelloClientInfo,
    HelloClientPlatform, ImportAgentOptions, MaxUtf16String, NonEmptyString,
    NotificationPreferences, OutboundRead, ProviderUsageListResponse, RestartRequestedAck,
    RpcErrorPayload, ServerInfoStatusPayload, SessionEventSubscription,
    SessionEventsSetSubscriptionRequestPayload, SessionInboundMessage, SessionOutboundMessage,
    SetAgentTimelineSubscriptionRequestPayload, SubscribeRequest, SyncCursor,
    UploadedFileAttachment, UsageListReportsRequestPayload, UsageReportEntry,
    WORKSPACE_ARCHIVE_UNDO_FEATURE, WORKSPACE_ARCHIVE_WARNINGS_CAPABILITY,
    WORKSPACE_ARCHIVE_WARNINGS_FEATURE, WORKSPACE_LABELS_FEATURE, WORKSPACE_MARK_UNREAD_FEATURE,
    WS_PROTOCOL_VERSION, WSInboundMessage, WSOutboundMessage, WorkspaceLabelListResponsePayload,
    WorkspaceLabelSyncCursor, decode_ws_outbound, encode_file_begin, encode_file_chunk,
    encode_file_end, encode_ws_inbound, is_response_message_type, read_ws_outbound_lenient,
};
use paseo_protocol::{DeviceKeyAlgorithm, HelloAuth, HelloDevice, InviteToken};
use paseo_protocol::{
    OptionalNullable, PluginId, PluginRpcInvokeRequestPayload, PluginRpcSubscribeRequestPayload,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use transport::Route;

use uuid::Uuid;

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PLUGIN_SOURCE_TIMEOUT: Duration = Duration::from_secs(300);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Upstream `CLIENT_CAPS.ownedSubscriptions` hello capability.
const OWNED_SUBSCRIPTIONS_CAPABILITY: &str = "owned_subscriptions";
/// Upstream server_info feature for host-owned subscriptions.
const OWNED_SUBSCRIPTIONS_FEATURE: &str = "ownedSubscriptions";
/// Upstream `LegacySubscriptions` local listener id prefix.
const LEGACY_SUBSCRIPTION_PREFIX: &str = "legacy:";
/// Upstream server_info feature: a legacy host accepts
/// `agent.timeline.set_subscription.request`.
const SELECTIVE_AGENT_TIMELINE_FEATURE: &str = "selectiveAgentTimeline";
/// Upstream server_info feature: a legacy host accepts
/// `session.events.set_subscription.request` for the legacy event set.
const EXPLICIT_EVENT_SUBSCRIPTIONS_FEATURE: &str = "explicitEventSubscriptions";
/// Upstream `assertSubscriptionSnapshot` error (`packages/client/src/connection/owned.ts`).
pub const OMITTED_SUBSCRIPTION_ID: &str = "The host omitted its subscription ID";
/// Upstream server_info feature: the host serves `usage.list_reports.request`.
const USAGE_SOURCES_FEATURE: &str = "usageSources";
/// Upstream server_info feature: the host serves `project.list.request`.
const PROJECT_LIST_FEATURE: &str = "projectList";
const PROJECT_REMOVE_FEATURE: &str = "projectRemove";
const PROJECT_CUSTOM_ICON_FEATURE: &str = "projectCustomIcon";
const ENTITY_METADATA_FEATURE: &str = "entityMetadata";
const BACKGROUND_WORKSPACES_FEATURE: &str = "backgroundWorkspaces";
const DIRECTORY_SYNC_FEATURE: &str = "directorySync";
/// Upstream server_info feature: the host serves the legacy `provider.usage.list.request`.
const PROVIDER_USAGE_LIST_FEATURE: &str = "providerUsageList";
const DAEMON_SELF_UPDATE_FEATURE: &str = "daemonSelfUpdate";
/// Upstream server_info feature: the host accepts the
/// `status.usage_report_changed` event subscription.
const USAGE_REPORT_UPDATES_FEATURE: &str = "usageReportUpdates";
/// Upstream `server_info.features.uploadedImageAttachments`: the host reads `uploaded_file`
/// attachments with `role: "image"` back as images.
const UPLOADED_IMAGE_ATTACHMENTS_FEATURE: &str = "uploadedImageAttachments";
const CREATION_LIFECYCLE_FEATURE: &str = "creationLifecycle";
/// Events a legacy host can deliver through `session.events.set_subscription.request`
/// (upstream `isLegacyEvent`, `packages/client/src/connection/legacy.ts`).
const LEGACY_SESSION_EVENTS: [SessionEventSubscription; 5] = [
    SessionEventSubscription::ProjectUpdate,
    SessionEventSubscription::ProvidersSnapshotUpdate,
    SessionEventSubscription::AgentAttentionRequired,
    SessionEventSubscription::AgentPermissionRequest,
    SessionEventSubscription::AgentPermissionResolved,
];

pub type WarningSink = Arc<dyn Fn(&str) + Send + Sync>;
pub(crate) type DaemonWriter = SplitSink<DaemonWebSocket, Message>;
pub(crate) type DaemonReader = SplitStream<DaemonWebSocket>;

/// A carrier connection with a host route opened but no route handshake sent yet.
pub(crate) struct RouteCarrier {
    pub(crate) writer: DaemonWriter,
    pub(crate) reader: DaemonReader,
    pub(crate) route_id: String,
    pub(crate) frames: FrameTransportConfig,
}

/// What the user typed after a daemon refused the connection.
#[derive(Clone, PartialEq, Eq)]
pub enum Entered {
    Password(String),
    Invite(String),
}

#[derive(Clone)]
pub struct ClientIdentity {
    /// Used instead of every other way to sign in.
    pub entered: Option<Entered>,
    /// Override system trust for TLS connections, including reconnects using this identity.
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    pub password: Option<String>,
    /// Prove the key of this device along with a password too, so that the daemon remembers it.
    /// Without one the key is the way to sign in, and always goes along.
    pub enroll_device: bool,
    #[doc(hidden)]
    pub ssh_program: Option<PathBuf>,
    /// Override the default codec offer, including on local connections.
    pub frame_codecs: Option<Vec<String>>,
    pub warning_sink: Option<WarningSink>,
    /// Hello `clientType`; upstream sends `cli` for the CLI and `browser` for the desktop app.
    pub client_type: ClientType,
    pub app_kind: String,
    pub app_version: String,
    pub client_id_file_name: String,
    /// Opt in only when the consumer applies agent.timeline.rewind deltas.
    pub timeline_rewind_operations: bool,
}

impl fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("client_type", &self.client_type)
            .field("app_kind", &self.app_kind)
            .field("app_version", &self.app_version)
            .finish_non_exhaustive()
    }
}

impl ClientIdentity {
    pub fn new(
        client_type: ClientType,
        app_kind: impl Into<String>,
        app_version: impl Into<String>,
        client_id_file_name: impl Into<String>,
    ) -> Self {
        Self {
            client_type,
            app_kind: app_kind.into(),
            app_version: app_version.into(),
            client_id_file_name: client_id_file_name.into(),
            timeline_rewind_operations: false,
            password: None,
            entered: None,
            enroll_device: false,
            tls_config: None,
            ssh_program: None,
            frame_codecs: None,
            warning_sink: None,
        }
    }
}

fn client_display_name(identity: &ClientIdentity) -> String {
    identity.app_kind.to_ascii_uppercase()
}

#[derive(Debug)]
pub enum ClientError {
    PasswordRequired,
    IncorrectPassword,
    /// The daemon refused the connection. It would refuse the next one the same way.
    Rejected {
        reason: String,
        message: String,
        action: Option<RejectionAction>,
        /// The kinds of credentials the daemon would take instead.
        accepts: Vec<String>,
    },
    Connect {
        message: String,
    },
    Protocol {
        message: String,
    },
    Timeout {
        message: String,
    },
    Closed {
        message: String,
    },
    /// A daemon frame answering request `request_id` could not be decoded by
    /// this client. As upstream, only that request fails; the connection stays
    /// usable. [`DaemonClient::request`] reports the same condition as
    /// [`ClientError::Protocol`].
    InvalidResponse {
        request_id: String,
        response_type: String,
        message: String,
    },
    /// The daemon answered a request with `rpc_error`; the connection stays
    /// usable.
    Rpc {
        /// The rejected request's id.
        request_id: String,
        /// Upstream `requestType`, when the daemon reports it.
        request_type: Option<String>,
        code: Option<String>,
        message: String,
    },
}

/// A web page that helps with a refused connection, like one to sign in on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectionAction {
    pub url: String,
    pub label: Option<String>,
}

impl RejectionAction {
    /// Newer daemons may offer other things.
    fn read(action: &Value) -> Option<Self> {
        let url = action["url"].as_str()?;
        let web = ["https://", "http://"].iter().any(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        });
        (action["type"] == "open_url" && web).then(|| Self {
            url: url.to_owned(),
            label: action["label"].as_str().map(str::to_owned),
        })
    }
}

/// Upstream `describeHelloRejection`.
fn describe_rejection(reason: &str) -> String {
    match reason {
        "incompatible_protocol" => "Incompatible protocol version",
        "auth_required" => "Authentication required",
        "invalid_credential" => "Device credential rejected",
        "invalid_invite" => "Invalid invite",
        "invite_expired" => "Invite expired",
        "account_revoked" => "Account revoked",
        _ => return format!("Connection refused ({reason})"),
    }
    .to_owned()
}

impl ClientError {
    pub(crate) fn connect(message: impl Into<String>) -> Self {
        Self::Connect {
            message: message.into(),
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
        }
    }

    fn closed(message: impl Into<String>) -> Self {
        Self::Closed {
            message: message.into(),
        }
    }

    fn rpc(payload: RpcErrorPayload) -> Self {
        Self::Rpc {
            request_id: payload.request_id,
            request_type: payload.request_type,
            code: payload.code,
            message: payload.error,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PasswordRequired => formatter.write_str("daemon requires a password"),
            Self::IncorrectPassword => formatter.write_str("incorrect daemon password"),
            Self::Rejected { message, .. }
            | Self::Connect { message }
            | Self::Protocol { message }
            | Self::Timeout { message }
            | Self::Closed { message }
            | Self::InvalidResponse { message, .. }
            | Self::Rpc { message, .. } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ClientError {}

#[derive(Debug, PartialEq)]
pub enum PluginRpcOutput {
    /// None means omitted. Explicit null is Some(Value::Null).
    Json(Option<Value>),
    Binary(Vec<u8>),
}

#[derive(Debug, PartialEq)]
pub enum PluginRpcEvent {
    Json(Value),
    Binary(Vec<u8>),
    Closed(Option<String>),
}

const PLUGIN_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const PLUGIN_QUEUE_EVENTS: usize = 1024;
const OVERFLOW_RELEASE_PREFIX: &str = "plugin-overflow:";

#[derive(Default)]
struct PluginQueue {
    events: VecDeque<(u64, usize, PluginRpcEvent)>,
    bytes: usize,
    closed: bool,
    releasing: bool,
}

impl PluginQueue {
    // Charge JSON by its original frame length and binary by its payload.
    // Return true exactly once when the host needs to release this stream.
    fn push(&mut self, sequence: u64, bytes: usize, event: PluginRpcEvent) -> bool {
        if self.closed {
            return false;
        }
        if self.events.len() >= PLUGIN_QUEUE_EVENTS || bytes > PLUGIN_QUEUE_BYTES - self.bytes {
            self.events.clear();
            self.bytes = 0;
            self.closed = true;
            self.releasing = true;
            self.events.push_back((
                sequence,
                0,
                PluginRpcEvent::Closed(Some(
                    "plugin RPC event queue exceeded 16 MiB or 1024 events".into(),
                )),
            ));
            return true;
        }
        self.closed = matches!(event, PluginRpcEvent::Closed(_));
        self.bytes += bytes;
        self.events.push_back((sequence, bytes, event));
        false
    }

    fn pop(&mut self) -> Option<PluginRpcEvent> {
        let (_, bytes, event) = self.events.pop_front()?;
        self.bytes -= bytes;
        Some(event)
    }

    fn finished(&self) -> bool {
        self.closed && !self.releasing && self.events.is_empty()
    }
}

type SharedPluginQueue = Arc<Mutex<PluginQueue>>;

pub struct PluginRpcReceiver {
    id: String,
    queue: SharedPluginQueue,
}

impl PluginRpcReceiver {
    /// Drive the subscribing connection until an event arrives. After close or
    /// release, drain queued events before returning None.
    pub async fn recv(
        &mut self,
        client: &mut DaemonClient,
    ) -> Result<Option<PluginRpcEvent>, ClientError> {
        loop {
            {
                let mut queue = self.queue.lock().unwrap();
                let event = queue.pop();
                if queue.finished()
                    && client
                        .plugin_subscriptions
                        .get(&self.id)
                        .is_some_and(|q| Arc::ptr_eq(q, &self.queue))
                {
                    client.plugin_subscriptions.remove(&self.id);
                }
                if event.is_some() || queue.closed || Arc::strong_count(&self.queue) == 1 {
                    return Ok(event);
                }
            }
            client.pump_plugin_frame().await?;
        }
    }
}

fn check_schedule_error(
    request_id: String,
    request_type: &str,
    error: &paseo_protocol::RequiredNullable<String>,
) -> Result<(), ClientError> {
    if let Some(message) = error.as_option() {
        return Err(ClientError::Rpc {
            request_id,
            request_type: Some(request_type.to_owned()),
            code: None,
            message: message.clone(),
        });
    }
    Ok(())
}

impl DaemonClient {
    pub async fn list_directory(
        &mut self,
        cwd: &str,
        path: Option<&str>,
    ) -> Result<paseo_protocol::FileExplorerResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::list_directory_request(&request_id, cwd, path);
        let SessionOutboundMessage::FileExplorerResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected file_explorer_response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn read_file(
        &mut self,
        cwd: &str,
        path: &str,
        max_bytes: Option<u64>,
    ) -> Result<paseo_protocol::FileExplorerResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::read_file_request(&request_id, cwd, path, max_bytes);
        let SessionOutboundMessage::FileExplorerResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected file_explorer_response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// The subscription ID is empty when the host refused a `diff.subscribe`.
    /// Pass `None` for a host-assigned ID. Subsequent full snapshots arrive as
    /// [`SessionOutboundMessage::CheckoutDiffUpdate`] via [`Self::next_session_message`].
    pub async fn subscribe_checkout_diff(
        &mut self,
        cwd: &str,
        compare: paseo_protocol::CheckoutDiffCompare,
        subscription_id: Option<String>,
    ) -> Result<paseo_protocol::SubscribeCheckoutDiffResponsePayload, ClientError> {
        if let Some(payload) = self.subscribe_diff_stream(cwd, &compare).await? {
            return Ok(payload);
        }
        let request_id = new_request_id();
        let message =
            crate::subscribe_checkout_diff_request(&request_id, cwd, compare, subscription_id);
        let SessionOutboundMessage::SubscribeCheckoutDiffResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected subscribe_checkout_diff_response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_file_subscribe(
        &mut self,
        cwd: &str,
        path: &str,
        subscription_id: Option<String>,
    ) -> Result<paseo_protocol::FsFileSubscribeResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_file_subscribe_request(&request_id, cwd, path, subscription_id);
        let SessionOutboundMessage::FsFileSubscribeResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.file.subscribe.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_file_unsubscribe(
        &mut self,
        subscription_id: &str,
    ) -> Result<paseo_protocol::FsFileUnsubscribeResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_file_unsubscribe_request(&request_id, subscription_id);
        let SessionOutboundMessage::FsFileUnsubscribeResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.file.unsubscribe.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_file_write(
        &mut self,
        cwd: &str,
        path: &str,
        content: String,
        content_encoding: Option<paseo_protocol::FileContentEncoding>,
        expected_modified_at: &str,
        expected_revision: Option<String>,
    ) -> Result<paseo_protocol::FsFileWriteResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_file_write_request(
            &request_id,
            cwd,
            path,
            content,
            content_encoding,
            expected_modified_at,
            expected_revision,
        );
        let SessionOutboundMessage::FsFileWriteResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.file.write.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_entry_create(
        &mut self,
        cwd: &str,
        parent_path: &str,
        name: &str,
        kind: paseo_protocol::FileExplorerEntryKind,
    ) -> Result<paseo_protocol::FsEntryCreateResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_entry_create_request(&request_id, cwd, parent_path, name, kind);
        let SessionOutboundMessage::FsEntryCreateResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.entry.create.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_entry_rename(
        &mut self,
        cwd: &str,
        path: &str,
        name: &str,
    ) -> Result<paseo_protocol::FsEntryRenameResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_entry_rename_request(&request_id, cwd, path, name);
        let SessionOutboundMessage::FsEntryRenameResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.entry.rename.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_entry_duplicate(
        &mut self,
        cwd: &str,
        path: &str,
    ) -> Result<paseo_protocol::FsEntryDuplicateResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_entry_duplicate_request(&request_id, cwd, path);
        let SessionOutboundMessage::FsEntryDuplicateResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.entry.duplicate.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn fs_entry_delete(
        &mut self,
        cwd: &str,
        path: &str,
    ) -> Result<paseo_protocol::FsEntryDeleteResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fs_entry_delete_request(&request_id, cwd, path);
        let SessionOutboundMessage::FsEntryDeleteResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected fs.entry.delete.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn pull_request_timeline(
        &mut self,
        cwd: &str,
        number: u64,
        repo_owner: &str,
        repo_name: &str,
    ) -> Result<paseo_protocol::PullRequestTimelineResponse, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::PullRequestTimeline(Box::new(
            paseo_protocol::PullRequestTimelineRequest {
                cwd: cwd.to_owned(),
                pr_number: number.into(),
                repo_owner: repo_owner.to_owned(),
                repo_name: repo_name.to_owned(),
                request_id: request_id.clone(),
            },
        ));
        let SessionOutboundMessage::PullRequestTimelineResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected pull_request_timeline_response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// Reads a check's output and failed logs. The request gets its id here.
    pub async fn check_details(
        &mut self,
        mut request: paseo_protocol::CheckoutForgeGetCheckDetailsRequest,
    ) -> Result<paseo_protocol::CheckoutForgeGetCheckDetailsResponse, ClientError> {
        let request_id = new_request_id();
        request.request_id = request_id.clone();
        let message = SessionInboundMessage::CheckoutForgeGetCheckDetails(Box::new(request));
        let SessionOutboundMessage::CheckoutForgeGetCheckDetailsResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected checkout.forge.get_check_details.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn checkout_discard_changes(
        &mut self,
        cwd: &str,
        paths: Vec<String>,
    ) -> Result<paseo_protocol::CheckoutMutationResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::checkout_discard_changes_request(&request_id, cwd, paths);
        let SessionOutboundMessage::CheckoutDiscardChangesResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected checkout.discard_changes.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn file_download_token(
        &mut self,
        cwd: &str,
        path: &str,
    ) -> Result<paseo_protocol::FileDownloadTokenResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::file_download_token_request(&request_id, cwd, path);
        let SessionOutboundMessage::FileDownloadTokenResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected file_download_token_response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn schedule_list(
        &mut self,
    ) -> Result<paseo_protocol::ScheduleListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_list_request(&request_id);
        let SessionOutboundMessage::ScheduleListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/list/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/list", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_create(
        &mut self,
        prompt: &str,
        cadence: paseo_protocol::ScheduleCadence,
        target: paseo_protocol::ScheduleCreateTarget,
        options: crate::ScheduleCreateOptions,
    ) -> Result<paseo_protocol::ScheduleCreateResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_create_request(&request_id, prompt, cadence, target, options);
        let SessionOutboundMessage::ScheduleCreateResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/create/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/create", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_inspect(
        &mut self,
        schedule_id: &str,
    ) -> Result<paseo_protocol::ScheduleInspectResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_inspect_request(&request_id, schedule_id);
        let SessionOutboundMessage::ScheduleInspectResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/inspect/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/inspect", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_logs(
        &mut self,
        schedule_id: &str,
    ) -> Result<paseo_protocol::ScheduleLogsResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_logs_request(&request_id, schedule_id);
        let SessionOutboundMessage::ScheduleLogsResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/logs/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/logs", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_pause(
        &mut self,
        schedule_id: &str,
    ) -> Result<paseo_protocol::SchedulePauseResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_pause_request(&request_id, schedule_id);
        let SessionOutboundMessage::SchedulePauseResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/pause/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/pause", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_resume(
        &mut self,
        schedule_id: &str,
    ) -> Result<paseo_protocol::ScheduleResumeResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_resume_request(&request_id, schedule_id);
        let SessionOutboundMessage::ScheduleResumeResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/resume/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/resume", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_delete(
        &mut self,
        schedule_id: &str,
    ) -> Result<paseo_protocol::ScheduleDeleteResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_delete_request(&request_id, schedule_id);
        let SessionOutboundMessage::ScheduleDeleteResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/delete/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/delete", &payload.error)?;
        Ok(*payload)
    }

    /// The daemon replies only after the run finishes. Allow time for the full run.
    pub async fn schedule_run_once(
        &mut self,
        schedule_id: &str,
        timeout: Duration,
    ) -> Result<paseo_protocol::ScheduleRunOnceResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_run_once_request(&request_id, schedule_id);
        let SessionOutboundMessage::ScheduleRunOnceResponse { payload } = self
            .request_with_timeout(message, &request_id, timeout)
            .await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/run-once/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/run-once", &payload.error)?;
        Ok(*payload)
    }

    pub async fn schedule_update(
        &mut self,
        schedule_id: &str,
        patch: crate::SchedulePatch,
    ) -> Result<paseo_protocol::ScheduleUpdateResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::schedule_update_request(&request_id, schedule_id, patch);
        let SessionOutboundMessage::ScheduleUpdateResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected schedule/update/response from daemon",
            ));
        };
        check_schedule_error(request_id, "schedule/update", &payload.error)?;
        Ok(*payload)
    }
}

impl DaemonClient {
    /// Consume the oldest queued event across all plugin subscriptions, sharing
    /// the same queues as individual receivers. Returns None when none remain.
    pub async fn recv_plugin_rpc_event(
        &mut self,
    ) -> Result<Option<(String, PluginRpcEvent)>, ClientError> {
        loop {
            let mut active = false;
            let next = self
                .plugin_subscriptions
                .iter()
                .filter_map(|(id, q)| {
                    let queue = q.lock().unwrap();
                    active |= !queue.closed;
                    queue.events.front().map(|(seq, _, _)| (*seq, id.clone()))
                })
                .min();
            if let Some((_, id)) = next {
                let mut queue = self.plugin_subscriptions[&id].lock().unwrap();
                let event = queue.pop();
                let finished = queue.finished();
                drop(queue);
                if finished {
                    self.plugin_subscriptions.remove(&id);
                }
                if let Some(event) = event {
                    return Ok(Some((id, event)));
                }
            } else if !active {
                return Ok(None);
            } else {
                self.pump_plugin_frame().await?;
            }
        }
    }

    async fn pump_plugin_frame(&mut self) -> Result<(), ClientError> {
        if let Some(WSOutboundMessage::Session { message }) = self.read_live_frame().await? {
            self.pending_events.push_back(message);
        }
        Ok(())
    }

    async fn queue_plugin_event(
        &mut self,
        id: &str,
        bytes: usize,
        event: PluginRpcEvent,
    ) -> Result<bool, ClientError> {
        let Some(queue) = self.plugin_subscriptions.get(id) else {
            return Ok(false);
        };
        self.plugin_sequence += 1;
        let overflow = queue
            .lock()
            .unwrap()
            .push(self.plugin_sequence, bytes, event);
        if overflow {
            // Do not recursively wait for a response while reading another RPC.
            let request_id = format!("{OVERFLOW_RELEASE_PREFIX}{}", new_request_id());
            self.send(subscription_release_request(&request_id, id))
                .await?;
        }
        Ok(true)
    }

    async fn route_plugin_event(
        &mut self,
        message: &SessionOutboundMessage,
        bytes: usize,
    ) -> Result<bool, ClientError> {
        match message {
            SessionOutboundMessage::PluginRpcEvent { payload } => {
                let event = payload.event.as_value().cloned().unwrap_or(Value::Null);
                self.queue_plugin_event(
                    &payload.subscription_id,
                    bytes,
                    PluginRpcEvent::Json(event),
                )
                .await
            }
            SessionOutboundMessage::PluginRpcClosed { payload } => {
                self.queue_plugin_event(
                    &payload.subscription_id,
                    bytes,
                    PluginRpcEvent::Closed(payload.error.clone()),
                )
                .await
            }
            SessionOutboundMessage::SubscriptionReleaseResponse { payload }
                if payload.request_id.starts_with(OVERFLOW_RELEASE_PREFIX) =>
            {
                // Ignore in-flight events up to the release acknowledgement.
                if let Some(queue) = self.plugin_subscriptions.get(&payload.subscription_id) {
                    let mut queue = queue.lock().unwrap();
                    queue.releasing = false;
                    let finished = queue.finished();
                    drop(queue);
                    if finished {
                        self.plugin_subscriptions.remove(&payload.subscription_id);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn route_binary(
        &mut self,
        bytes: &[u8],
        pending: Option<&str>,
    ) -> Result<Option<Vec<u8>>, ClientError> {
        if self.queue_terminal_frame(bytes) {
            return Ok(None);
        }
        if let Some(slot) = diff_frame_slot(bytes) {
            self.receive_diff_frame(slot, bytes);
            return Ok(None);
        }
        match decode_plugin_frame(bytes) {
            Ok(PluginFrame::Output {
                request_id,
                payload,
            }) if pending == Some(request_id) => return Ok(Some(payload.to_vec())),
            Ok(PluginFrame::Event {
                subscription_id,
                payload,
            }) => {
                self.queue_plugin_event(
                    subscription_id,
                    payload.len(),
                    PluginRpcEvent::Binary(payload.to_vec()),
                )
                .await?;
            }
            _ => {
                #[cfg(debug_assertions)]
                eprintln!("paseo: ignored unexpected or malformed binary frame");
            }
        }
        Ok(None)
    }
}

enum BinaryMode {
    None,
    Plugin,
    File(Option<u64>),
}

enum Reply {
    File(FileBytes),
    Session(SessionOutboundMessage),
    Binary(Vec<u8>),
}

impl Reply {
    fn session(self) -> Result<SessionOutboundMessage, ClientError> {
        match self {
            Self::Session(message) => Ok(message),
            Self::File(_) => Err(ClientError::protocol("unexpected file response")),
            Self::Binary(_) => Err(ClientError::protocol(
                "binary plugin response requires invoke_plugin_rpc_output",
            )),
        }
    }
}

pub struct DaemonClient {
    encoder: FrameEncoder,
    decoder: FrameDecoder,
    warning_sink: Option<WarningSink>,
    writer: Option<DaemonWriter>,
    reader: Option<DaemonReader>,
    plugin_subscriptions: BTreeMap<String, SharedPluginQueue>,
    plugin_sequence: u64,
    pending_events: VecDeque<SessionOutboundMessage>,
    /// This client's `diff.subscribe` subscriptions by slot.
    diff_streams: BTreeMap<u8, diffs::DiffStream>,
    server_info: ServerInfoStatusPayload,
    request_timeout: Duration,
    unrecognized_frames: u64,
    /// Terminal stream frames, queued once a terminal subscription was requested.
    terminal_frames: Option<VecDeque<terminals::TerminalStreamChunk>>,
    route: Option<Box<Route>>,
    shared: Option<shared::SharedHandle>,
}

/// An accepted `agent.timeline.set_subscription.request` or
/// `session.events.set_subscription.request`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedSubscription {
    pub request_id: String,
    /// The host-assigned id that tags this subscription's frames. Always set on
    /// an owned connection; `None` on a legacy host, whose frames are untagged.
    pub subscription_id: Option<String>,
}

impl DaemonClient {
    pub async fn connect(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
        identity: &ClientIdentity,
    ) -> Result<Self, ClientError> {
        Self::connect_target(listen, client_home, timeout_duration, identity, None).await
    }

    /// Connect to the managing daemon, perform the ordinary hello, and open a host
    /// route to `server_id`. Returns the raw carrier once the route is open so a
    /// network tunnel can send `tunnel_hello` as the route's first text frame.
    pub(crate) async fn open_route_carrier(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
        identity: &ClientIdentity,
        server_id: &str,
    ) -> Result<RouteCarrier, ClientError> {
        let endpoint = crate::parse_daemon_endpoint(listen)
            .map_err(|error| ClientError::connect(error.to_string()))?;
        let client_id = get_or_create_client_id(client_home, identity)?;
        let mut client = Self::sign_in(
            &endpoint,
            &client_id,
            client_home,
            timeout_duration,
            identity,
        )
        .await?;
        if !server_feature(client.server_info(), "connectedHosts") {
            return Err(ClientError::protocol(
                "managing daemon does not advertise connectedHosts",
            ));
        }
        let opened = client
            .hosts_route_open(server_id, &new_request_id())
            .await?;
        let frames = negotiated_frames(
            client.server_info(),
            &advertised_codecs(identity, endpoint.local),
        );
        let writer = client
            .writer
            .take()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        let reader = client
            .reader
            .take()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        Ok(RouteCarrier {
            writer,
            reader,
            route_id: opened.route_id,
            frames,
        })
    }

    /// Open a routed session with one deadline for both handshakes and route.open.
    pub async fn connect_routed(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
        identity: &ClientIdentity,
        server_id: &str,
    ) -> Result<Self, ClientError> {
        Self::connect_target(
            listen,
            client_home,
            timeout_duration,
            identity,
            Some(server_id),
        )
        .await
    }

    async fn connect_target(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
        identity: &ClientIdentity,
        destination: Option<&str>,
    ) -> Result<Self, ClientError> {
        let endpoint = crate::parse_daemon_endpoint(listen)
            .map_err(|error| ClientError::connect(error.to_string()))?;
        let client_id = get_or_create_client_id(client_home, identity)?;
        timeout(timeout_duration, async {
            let mut client = Self::sign_in(
                &endpoint,
                &client_id,
                client_home,
                timeout_duration,
                identity,
            )
            .await?;
            let Some(server_id) = destination else {
                return Ok(client);
            };
            if !server_feature(client.server_info(), "connectedHosts") {
                return Err(ClientError::protocol(
                    "managing daemon does not advertise connectedHosts",
                ));
            }
            let opened = client
                .hosts_route_open(server_id, &new_request_id())
                .await?;
            client.pending_events.clear();
            client.route = Some(Box::new(Route::new(opened.route_id)));
            // Credentials are for the carrier only. B inherits A's authenticated host link.
            let codecs = advertised_codecs(identity, false);
            let hello = upstream_hello(&client_id, identity, &Proof::default(), &codecs);
            client.write_message(hello).await?;
            loop {
                match client.read_live_frame().await? {
                    Some(WSOutboundMessage::Session {
                        message: SessionOutboundMessage::Status { payload },
                    }) => {
                        if payload.server_id.as_str() != server_id {
                            return Err(ClientError::protocol(format!(
                                "expected routed host {server_id}, got {}",
                                payload.server_id.as_str()
                            )));
                        }
                        client
                            .route
                            .as_mut()
                            .expect("route opened")
                            .negotiate(negotiated_frames(&payload, &codecs));
                        client.server_info = *payload;
                        return Ok(client);
                    }
                    Some(WSOutboundMessage::HelloRejected { .. }) => {
                        return Err(ClientError::connect("routed hello rejected"));
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| ClientError::Timeout {
            message: "timed out connecting to daemon".into(),
        })?
    }

    /// An invitation lets one connection in. The others sign in with the key it enrolled.
    async fn sign_in(
        endpoint: &crate::DaemonEndpoint,
        client_id: &str,
        home: &Path,
        request_timeout: Duration,
        identity: &ClientIdentity,
    ) -> Result<Self, ClientError> {
        let hello =
            |proof| Self::connect_and_hello(endpoint, client_id, proof, request_timeout, identity);
        let proof = resolve_proof(endpoint, identity, home)?;
        let Some(invite) = proof.invite.clone() else {
            return hello(proof).await;
        };
        let enrolled = Proof {
            device: DeviceKey::load_or_create(home).ok(),
            ..Proof::default()
        };
        static JOINED: LazyLock<tokio::sync::Mutex<HashSet<(PathBuf, String)>>> =
            LazyLock::new(Default::default);
        let mut joined = JOINED.lock().await;
        let used = (home.to_owned(), invite);
        if joined.contains(&used) {
            drop(joined);
            return hello(enrolled).await;
        }
        let client = match hello(proof).await {
            // An earlier run of this program may have used it.
            Err(refused) if matches!(&refused, ClientError::Rejected { reason, .. } if reason == "invalid_invite") =>
            {
                let Ok(mut client) = hello(enrolled).await else {
                    return Err(refused);
                };
                // An open host lets everybody in. Only an enrolled key means that it was used here.
                let sessions = client.list_daemon_clients(false).await;
                if sessions.is_ok_and(|payload| {
                    payload.sessions.iter().any(|own| {
                        own.is_current_session
 && matches!(&own.auth_method, OptionalNullable::Value(method) if method == "unprotected")
                    })
                }) {
                    client.close().await;
                    return Err(refused);
                }
                client
            }
            answer => answer?,
        };
        joined.insert(used);
        Ok(client)
    }

    async fn connect_and_hello(
        endpoint: &crate::DaemonEndpoint,
        client_id: &str,
        proof: Proof,
        request_timeout: Duration,
        identity: &ClientIdentity,
    ) -> Result<Self, ClientError> {
        let password = match &proof.auth {
            Some(HelloAuth::Password { password }) => Some(password.as_str()),
            _ => None,
        };
        use paseo_protocol::binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES;
        use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES));
        let password_supplied = password.is_some();
        let authenticated = proof.auth.is_some() || proof.invite.is_some();
        let socket = crate::transport::open(endpoint, password, identity, config).await?;
        let codecs = advertised_codecs(identity, endpoint.local);
        let hello = upstream_hello(client_id, identity, &proof, &codecs);
        let (mut writer, mut reader) = socket.split();
        let hello_text = encode_ws_inbound(&hello)
            .map_err(|error| ClientError::protocol(format!("failed to encode hello: {error}")))?;
        writer
            .send(Message::text(hello_text))
            .await
            .map_err(|error| ClientError::connect(format!("failed to send hello: {error}")))?;

        loop {
            let Some(incoming) = reader.next().await else {
                return Err(ClientError::closed(
                    "daemon closed the connection before server_info",
                ));
            };
            let message = incoming.map_err(|error| {
                ClientError::connect(format!("failed while waiting for server_info: {error}"))
            })?;
            match message {
                Message::Text(text) => {
                    let outbound = decode_ws_outbound(text.as_str()).map_err(|error| {
                        if authenticated {
                            return ClientError::protocol("invalid daemon handshake frame");
                        }
                        ClientError::protocol(format!(
                            "invalid daemon handshake frame: {}",
                            error.message
                        ))
                    })?;
                    match outbound {
                        WSOutboundMessage::Session {
                            message: SessionOutboundMessage::Status { payload },
                        } => {
                            let frames = negotiated_frames(&payload, &codecs);
                            return Ok(Self {
                                encoder: FrameEncoder::new(frames.clone()),
                                decoder: FrameDecoder::new(frames),
                                warning_sink: identity.warning_sink.clone(),
                                writer: Some(writer),
                                reader: Some(reader),
                                server_info: *payload,
                                request_timeout,
                                pending_events: VecDeque::new(),
                                diff_streams: BTreeMap::new(),
                                plugin_subscriptions: BTreeMap::new(),
                                plugin_sequence: 0,
                                unrecognized_frames: 0,
                                terminal_frames: None,
                                route: None,
                                shared: None,
                            });
                        }
                        WSOutboundMessage::HelloChallenge {
                            nonce,
                            daemon_public_key_b64,
                            server_id,
                        } => {
                            let device = proof.device.as_ref().ok_or_else(|| {
                                ClientError::protocol("unexpected device challenge")
                            })?;
                            let signed = paseo_protocol::device_auth_transcript(
                                server_id.as_deref().unwrap_or_default(),
                                &daemon_public_key_b64,
                                &nonce,
                            );
                            let answer = encode_ws_inbound(&WSInboundMessage::HelloProof {
                                alg: DeviceKeyAlgorithm::Ed25519,
                                signature_b64: device.sign_b64(&signed),
                            })
                            .map_err(|error| {
                                ClientError::protocol(format!("failed to encode proof: {error}"))
                            })?;
                            writer.send(Message::text(answer)).await.map_err(|error| {
                                ClientError::connect(format!("failed to send proof: {error}"))
                            })?;
                        }
                        WSOutboundMessage::HelloRejected {
                            reason,
                            message,
                            action,
                            accepts,
                        } => {
                            match reason.as_str() {
                                "password_required" => return Err(ClientError::PasswordRequired),
                                "incorrect_password" => return Err(ClientError::IncorrectPassword),
                                _ => {}
                            }
                            return Err(ClientError::Rejected {
                                message: message
                                    .unwrap_or_else(|| describe_rejection(reason.as_str())),
                                reason: reason.into_string(),
                                action: action.as_ref().and_then(RejectionAction::read),
                                accepts: accepts
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(NonEmptyString::into_string)
                                    .collect(),
                            });
                        }
                        WSOutboundMessage::Pong => {}
                        WSOutboundMessage::Session { .. } => {}
                    }
                }
                Message::Close(frame) => {
                    if let Some(close) = &frame
                        && u16::from(close.code) == 4401
                    {
                        return Err(
                            if close.reason.eq_ignore_ascii_case("Incorrect password")
                                || (password_supplied
                                    && !close.reason.eq_ignore_ascii_case("Password required"))
                            {
                                ClientError::IncorrectPassword
                            } else {
                                ClientError::PasswordRequired
                            },
                        );
                    }
                    let detail = frame
                        .filter(|_| !authenticated)
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "connection closed before server_info".to_owned());
                    return Err(ClientError::closed(detail));
                }
                Message::Binary(_) => {
                    #[cfg(debug_assertions)]
                    eprintln!("paseo: ignored binary frame before server_info");
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }

    pub fn server_info(&self) -> &ServerInfoStatusPayload {
        &self.server_info
    }

    /// Whether subscriptions on this connection are host-owned (upstream
    /// `ConnectionSubscriptions.restore`): the daemon advertises the
    /// `ownedSubscriptions` feature and this client always advertises the
    /// `owned_subscriptions` capability.
    pub fn owned_subscriptions(&self) -> bool {
        server_owns_subscriptions(&self.server_info)
    }

    /// The `subscribe` field for a directory subscription request. A modern
    /// daemon assigns subscription ids and rejects client-chosen ones, so the
    /// request carries none and the caller reads the id from the response's
    /// `subscriptionId`. Against a legacy daemon the id is a local
    /// `legacy:<uuid>` listener id, as the upstream client sends.
    pub fn subscribe_request(&self) -> SubscribeRequest {
        subscribe_request_for(&self.server_info)
    }

    /// Whether this connection takes `agent.timeline.set_subscription.request`:
    /// always on an owned connection, and on a legacy host only when it
    /// advertises `selectiveAgentTimeline` (upstream `LegacySubscriptions.request`).
    /// Otherwise the host streams every agent's timeline implicitly.
    pub fn takes_timeline_subscriptions(&self) -> bool {
        self.owned_subscriptions()
            || server_feature(&self.server_info, SELECTIVE_AGENT_TIMELINE_FEATURE)
    }

    pub fn supports_timeline_prompt_index(&self) -> bool {
        server_feature(&self.server_info, "agentTimelinePromptIndex")
    }

    pub fn supports_timeline_freshness_check(&self) -> bool {
        server_feature(&self.server_info, "timelineFreshnessCheck")
    }

    pub fn supports_whole_turn_timeline(&self) -> bool {
        server_feature(&self.server_info, "wholeTurnTimeline")
    }

    /// Builds a subscription for callers that handle interleaved live events themselves.
    /// Check [`Self::takes_timeline_subscriptions`] before sending.
    pub fn timeline_subscription_request(
        &self,
        request_id: &str,
        agent_ids: Vec<String>,
        cursors: Option<BTreeMap<String, AgentTimelineCursor>>,
    ) -> SessionInboundMessage {
        build_timeline_subscription_request(
            request_id,
            agent_ids,
            cursors.filter(|_| self.supports_timeline_freshness_check()),
        )
    }

    /// Whether this connection takes `session.events.set_subscription.request`:
    /// always on an owned connection, and on a legacy host only when it
    /// advertises `explicitEventSubscriptions`. Otherwise the host broadcasts
    /// permission and attention events implicitly.
    pub fn takes_event_subscriptions(&self) -> bool {
        self.owned_subscriptions()
            || server_feature(&self.server_info, EXPLICIT_EVENT_SUBSCRIPTIONS_FEATURE)
    }

    /// The events request to send for `events`, or `None` when this
    /// connection takes no event subscription or none of the events: a legacy
    /// host only knows the legacy event set (upstream `isLegacyEvent`), and
    /// `status.usage_report_changed` is only requested from hosts advertising
    /// `usageReportUpdates` (older hosts reject it).
    pub fn events_subscription_request(
        &self,
        request_id: &str,
        events: &[SessionEventSubscription],
        notifications: Option<bool>,
    ) -> Option<SessionInboundMessage> {
        if !self.takes_event_subscriptions() {
            return None;
        }
        let owned = self.owned_subscriptions();
        let usage_updates = self.supports_usage_report_updates();
        let events: Vec<SessionEventSubscription> = events
            .iter()
            .copied()
            .filter(|event| owned || LEGACY_SESSION_EVENTS.contains(event))
            .filter(|event| {
                usage_updates || *event != SessionEventSubscription::StatusUsageReportChanged
            })
            .collect();
        if events.is_empty() && !owned {
            return None;
        }
        Some(events_subscription_request(
            request_id,
            events,
            notifications,
        ))
    }

    /// Whether the host serves usage reports (upstream `supportsUsageReports`:
    /// the `usageSources` or legacy `providerUsageList` feature).
    pub fn supports_usage_reports(&self) -> bool {
        self.supports_usage_sources() || self.supports_provider_usage_list()
    }

    pub fn supports_provider_usage_list(&self) -> bool {
        server_feature(&self.server_info, PROVIDER_USAGE_LIST_FEATURE)
    }

    /// Set the live password, or remove it with `None`.
    pub async fn set_daemon_password(
        &mut self,
        password: Option<String>,
        current_password: Option<String>,
    ) -> Result<paseo_protocol::DaemonAuthPasswordSetResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message =
            Self::daemon_auth_password_set_request(&request_id, password, current_password);
        let SessionOutboundMessage::DaemonAuthPasswordSetResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected daemon.auth.password.set.response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// Fetch a snapshot without subscribing to subsequent changes.
    pub async fn list_daemon_clients(
        &mut self,
        include_internal: bool,
    ) -> Result<paseo_protocol::DaemonClientsListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = Self::daemon_clients_list_request(&request_id, include_internal);
        let SessionOutboundMessage::DaemonClientsListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected daemon.clients.list.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub fn supports_daemon_self_update(&self) -> bool {
        server_feature(&self.server_info, DAEMON_SELF_UPDATE_FEATURE)
    }

    /// Whether the host serves `usage.list_reports.request` (feature `usageSources`), the only
    /// usage request [`Self::list_usage_reports`] sends.
    pub fn supports_usage_sources(&self) -> bool {
        server_feature(&self.server_info, USAGE_SOURCES_FEATURE)
    }

    /// Whether the host serves `project.list.request` (feature `projectList`).
    pub fn supports_project_list(&self) -> bool {
        server_feature(&self.server_info, PROJECT_LIST_FEATURE)
    }

    pub fn supports_forge_search(&self) -> bool {
        server_feature(&self.server_info, "forgeSearch")
    }

    pub fn supports_project_remove(&self) -> bool {
        server_feature(&self.server_info, PROJECT_REMOVE_FEATURE)
    }

    pub fn supports_project_custom_icon(&self) -> bool {
        server_feature(&self.server_info, PROJECT_CUSTOM_ICON_FEATURE)
    }

    pub fn supports_entity_metadata(&self) -> bool {
        server_feature(&self.server_info, ENTITY_METADATA_FEATURE)
    }

    pub fn supports_background_workspaces(&self) -> bool {
        server_feature(&self.server_info, BACKGROUND_WORKSPACES_FEATURE)
    }

    pub fn supports_directory_sync(&self) -> bool {
        server_feature(&self.server_info, DIRECTORY_SYNC_FEATURE)
    }

    pub fn supports_workspace_labels(&self) -> bool {
        server_feature(&self.server_info, WORKSPACE_LABELS_FEATURE)
    }

    pub fn supports_workspace_mark_unread(&self) -> bool {
        server_feature(&self.server_info, WORKSPACE_MARK_UNREAD_FEATURE)
    }

    pub fn supports_workspace_archive_warnings(&self) -> bool {
        server_feature(&self.server_info, WORKSPACE_ARCHIVE_WARNINGS_FEATURE)
    }

    pub fn supports_workspace_archive_undo(&self) -> bool {
        server_feature(&self.server_info, WORKSPACE_ARCHIVE_UNDO_FEATURE)
    }

    pub async fn rewind_agent(
        &mut self,
        agent_id: &str,
        message_id: &str,
        mode: AgentRewindMode,
    ) -> Result<AgentRewindResponsePayload, ClientError> {
        let id = new_request_id();
        let request = crate::agent_rewind_request(&id, agent_id, message_id, mode);
        let SessionOutboundMessage::AgentRewindResponse { payload } =
            self.request(request, &id).await?
        else {
            return Err(ClientError::protocol("expected agent.rewind.response"));
        };
        if !payload.ok {
            return Err(ClientError::protocol(
                payload
                    .error
                    .into_option()
                    .unwrap_or_else(|| "Agent rewind failed".into()),
            ));
        }
        Ok(*payload)
    }

    pub async fn fetch_recent_provider_sessions(
        &mut self,
        options: FetchRecentProviderSessionsOptions,
    ) -> Result<FetchRecentProviderSessionsResponsePayload, ClientError> {
        let id = new_request_id();
        let request = crate::fetch_recent_provider_sessions_request(&id, options);
        let SessionOutboundMessage::FetchRecentProviderSessionsResponse { payload } =
            self.request(request, &id).await?
        else {
            return Err(ClientError::protocol(
                "expected fetch_recent_provider_sessions_response",
            ));
        };
        Ok(*payload)
    }

    pub async fn import_agent(
        &mut self,
        options: ImportAgentOptions,
    ) -> Result<AgentSnapshot, ClientError> {
        let timeout = self.request_timeout.max(IMPORT_TIMEOUT);
        self.import_agent_with_timeout(options, timeout).await
    }

    /// Override the import RPC deadline without extending connection setup.
    pub async fn import_agent_with_timeout(
        &mut self,
        options: ImportAgentOptions,
        timeout: Duration,
    ) -> Result<AgentSnapshot, ClientError> {
        let id = new_request_id();
        let request = crate::import_agent_request(&id, options);
        let SessionOutboundMessage::OtherStatus { payload } =
            self.request_with_timeout(request, &id, timeout).await?
        else {
            return Err(ClientError::protocol("expected import status"));
        };
        match payload.status.as_str() {
            "agent_resumed" => {
                serde_json::from_value::<AgentResumedStatusPayload>(payload.to_value())
                    .map(|result| *result.agent)
                    .map_err(|err| {
                        ClientError::protocol(format!("invalid agent_resumed status: {err}"))
                    })
            }
            "agent_create_failed" => {
                let failure =
                    serde_json::from_value::<AgentCreateFailedStatusPayload>(payload.to_value())
                        .map_err(|err| {
                            ClientError::protocol(format!(
                                "invalid agent_create_failed status: {err}"
                            ))
                        })?;
                Err(ClientError::protocol(failure.error))
            }
            _ => Err(ClientError::protocol(
                "expected agent_resumed or agent_create_failed status",
            )),
        }
    }

    pub async fn send_client_heartbeat(
        &mut self,
        payload: ClientHeartbeatPayload,
    ) -> Result<(), ClientError> {
        self.send(crate::client_heartbeat(payload)).await
    }

    pub async fn register_push_token(
        &mut self,
        token: &str,
        preferences: Option<NotificationPreferences>,
    ) -> Result<(), ClientError> {
        self.send(crate::register_push_token(token, preferences))
            .await
    }

    pub async fn clear_agent_attention(
        &mut self,
        ids: AgentIds,
    ) -> Result<ClearAgentAttentionResponsePayload, ClientError> {
        let id = new_request_id();
        let request = crate::clear_agent_attention_request(&id, ids);
        let SessionOutboundMessage::ClearAgentAttentionResponse { payload } =
            self.request(request, &id).await?
        else {
            return Err(ClientError::protocol(
                "expected clear_agent_attention_response",
            ));
        };
        Ok(*payload)
    }

    pub async fn unregister_push_token(&mut self, token: &str) -> Result<(), ClientError> {
        let id = new_request_id();
        let request = crate::push_unregister_request(&id, token);
        let SessionOutboundMessage::PushUnregisterResponse { .. } =
            self.request(request, &id).await?
        else {
            return Err(ClientError::protocol("expected push.unregister.response"));
        };
        Ok(())
    }

    pub fn supports_rewind(&self) -> bool {
        server_feature(&self.server_info, paseo_protocol::REWIND_FEATURE)
    }

    pub fn supports_timeline_rewind_operations(&self) -> bool {
        server_feature(
            &self.server_info,
            paseo_protocol::TIMELINE_REWIND_OPERATIONS_FEATURE,
        )
    }

    pub fn supports_import_session_workspace_target(&self) -> bool {
        server_feature(
            &self.server_info,
            paseo_protocol::IMPORT_SESSION_WORKSPACE_TARGET_FEATURE,
        )
    }

    pub fn supports_import_session_search(&self) -> bool {
        server_feature(
            &self.server_info,
            paseo_protocol::IMPORT_SESSION_SEARCH_FEATURE,
        )
    }

    pub fn supports_push_token_revocation(&self) -> bool {
        server_feature(
            &self.server_info,
            paseo_protocol::PUSH_TOKEN_REVOCATION_FEATURE,
        )
    }

    pub fn supports_push_notification_preferences(&self) -> bool {
        server_feature(
            &self.server_info,
            paseo_protocol::PUSH_NOTIFICATION_PREFERENCES_FEATURE,
        )
    }

    pub fn supports_agent_fork_context(&self) -> bool {
        server_feature(&self.server_info, AGENT_FORK_CONTEXT_FEATURE)
    }

    pub fn supports_agent_fork_context_cursor(&self) -> bool {
        server_feature(&self.server_info, AGENT_FORK_CONTEXT_CURSOR_FEATURE)
    }

    pub fn supports_agent_message_queue(&self) -> bool {
        server_feature(&self.server_info, AGENT_MESSAGE_QUEUE_FEATURE)
    }

    fn require_agent_message_queue(&self) -> Result<(), ClientError> {
        if self.supports_agent_message_queue() {
            Ok(())
        } else {
            Err(ClientError::protocol(
                "Update the host to view or manage an agent's message queue.",
            ))
        }
    }

    /// Whether the host pushes `status` / `usage_report_changed` to sources
    /// subscribed to `status.usage_report_changed` (feature `usageReportUpdates`).
    pub fn supports_usage_report_updates(&self) -> bool {
        server_feature(&self.server_info, USAGE_REPORT_UPDATES_FEATURE)
    }

    /// Whether the host takes images as uploaded files (`uploaded_file` with
    /// `role: "image"`; feature `uploadedImageAttachments`) instead of inline base64.
    pub fn supports_uploaded_image_attachments(&self) -> bool {
        server_feature(&self.server_info, UPLOADED_IMAGE_ATTACHMENTS_FEATURE)
    }

    /// Whether the host keeps creations by `idempotencyKey` (feature `creationLifecycle`):
    /// a create sent again under the same key resumes or answers the first one instead of
    /// starting another (upstream `CreationClient`).
    pub fn supports_creation_lifecycle(&self) -> bool {
        server_feature(&self.server_info, CREATION_LIFECYCLE_FEATURE)
    }

    /// Returns as soon as the host acknowledges the restart. It may close
    /// this connection immediately afterwards.
    pub async fn restart_server(
        &mut self,
        reason: Option<String>,
    ) -> Result<RestartRequestedAck, ClientError> {
        self.restart_server_with(reason, None).await
    }

    pub async fn restart_server_with(
        &mut self,
        reason: Option<String>,
        kill_terminals: Option<bool>,
    ) -> Result<RestartRequestedAck, ClientError> {
        let request_id = new_request_id();
        let reason = reason.filter(|reason| !reason.trim().is_empty());
        let message = crate::restart_server_request(&request_id, reason, kill_terminals);
        if let SessionOutboundMessage::OtherStatus { payload } =
            self.request(message, &request_id).await?
            && let Some(ack) = payload.restart_requested()
        {
            return ack.map_err(|error| {
                ClientError::protocol(format!("invalid restart_requested status: {error}"))
            });
        }
        Err(ClientError::protocol(
            "expected restart_requested status from daemon",
        ))
    }

    /// Progress frames are queued for [`Self::next_session_message`] while
    /// the five-minute deadline covers the entire update.
    pub async fn daemon_update(&mut self) -> Result<DaemonUpdateResult, ClientError> {
        self.run_daemon_update(None).await
    }

    /// Deliver correlated progress immediately instead of queuing it for the session reader.
    pub async fn daemon_update_with_progress(
        &mut self,
        mut on_progress: impl FnMut(DaemonUpdatePhase) + Send,
    ) -> Result<DaemonUpdateResult, ClientError> {
        self.run_daemon_update(Some(&mut on_progress)).await
    }

    async fn run_daemon_update(
        &mut self,
        on_progress: Option<&mut (dyn FnMut(DaemonUpdatePhase) + Send)>,
    ) -> Result<DaemonUpdateResult, ClientError> {
        let request_id = new_request_id();
        let message = crate::daemon_update_request(&request_id);
        let deadline = response_timeout(&message, self.request_timeout);
        self.send(message).await?;
        let result = self
            .read_response_within(&request_id, deadline, on_progress, BinaryMode::None)
            .await;
        let SessionOutboundMessage::DaemonUpdateResponse { payload } =
            self.note_transport(result)?.session()?
        else {
            return Err(ClientError::protocol(
                "expected daemon.update.response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// Search the checkout's forge on hosts advertising `forgeSearch`.
    pub async fn forge_search(
        &mut self,
        request: paseo_protocol::ForgeSearchRequest,
    ) -> Result<paseo_protocol::ForgeSearchResponse, ClientError> {
        let id = request.request_id.clone();
        let message = SessionInboundMessage::ForgeSearch(Box::new(request));
        let SessionOutboundMessage::ForgeSearchResponse { payload } =
            self.request(message, &id).await?
        else {
            return Err(ClientError::protocol(
                "expected forge.search.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn get_daemon_config(
        &mut self,
    ) -> Result<paseo_protocol::MutableDaemonConfig, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::GetDaemonConfig(Box::new(
            paseo_protocol::GetDaemonConfigRequestPayload {
                request_id: request_id.clone(),
            },
        ));
        let SessionOutboundMessage::GetDaemonConfigResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected get_daemon_config_response from daemon",
            ));
        };
        serde_json::from_value(payload.config).map_err(|e| ClientError::protocol(e.to_string()))
    }

    pub async fn set_daemon_config(
        &mut self,
        patch: paseo_protocol::MutableDaemonConfigPatch,
    ) -> Result<paseo_protocol::MutableDaemonConfig, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::SetDaemonConfig(Box::new(
            paseo_protocol::SetDaemonConfigRequestPayload {
                request_id: request_id.clone(),
                config: serde_json::json!(patch),
            },
        ));
        let SessionOutboundMessage::SetDaemonConfigResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected set_daemon_config_response from daemon",
            ));
        };
        serde_json::from_value(payload.config).map_err(|e| ClientError::protocol(e.to_string()))
    }

    pub async fn hosts_list(
        &mut self,
        observe: bool,
    ) -> Result<paseo_protocol::HostsListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_list_request(&request_id, observe);
        let SessionOutboundMessage::HostsListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.list.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn hosts_add(
        &mut self,
        input: paseo_protocol::HostsAddInput,
    ) -> Result<paseo_protocol::HostsAddResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_add_request(&request_id, input);
        let SessionOutboundMessage::HostsAddResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.add.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn hosts_update(
        &mut self,
        registration_id: &str,
        patch: paseo_protocol::HostsUpdatePatch,
    ) -> Result<paseo_protocol::HostsUpdateResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_update_request(&request_id, registration_id, patch);
        let SessionOutboundMessage::HostsUpdateResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.update.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn hosts_remove(
        &mut self,
        registration_id: &str,
    ) -> Result<paseo_protocol::HostsRemoveResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_remove_request(&request_id, registration_id);
        let SessionOutboundMessage::HostsRemoveResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.remove.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn hosts_route_open(
        &mut self,
        server_id: &str,
        scope_id: &str,
    ) -> Result<paseo_protocol::HostsRouteOpenResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_route_open_request(&request_id, server_id, scope_id);
        let SessionOutboundMessage::HostsRouteOpenResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.route.open.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn hosts_link_open(
        &mut self,
        channel_id: &str,
        flow_control: Option<bool>,
    ) -> Result<paseo_protocol::HostsLinkOpenResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::hosts_link_open_request(&request_id, channel_id, flow_control);
        let SessionOutboundMessage::HostsLinkOpenResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected hosts.link.open.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn tunnel_providers_list(
        &mut self,
    ) -> Result<paseo_protocol::TunnelProvidersListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::tunnel_providers_list_request(&request_id);
        let SessionOutboundMessage::TunnelProvidersListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected tunnel.providers.list.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn tunnel_exposures_list(
        &mut self,
        observe: bool,
    ) -> Result<paseo_protocol::TunnelExposuresListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::tunnel_exposures_list_request(&request_id, observe);
        let SessionOutboundMessage::TunnelExposuresListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected tunnel.exposures.list.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn tunnel_exposure_open(
        &mut self,
        provider_id: &str,
        target: paseo_protocol::TunnelTarget,
        id: Option<&str>,
    ) -> Result<paseo_protocol::TunnelExposureOpenResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::tunnel_exposure_open_request(&request_id, provider_id, target, id);
        let SessionOutboundMessage::TunnelExposureOpenResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected tunnel.exposure.open.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn tunnel_exposure_close(
        &mut self,
        exposure_id: &str,
    ) -> Result<paseo_protocol::TunnelExposureCloseResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::tunnel_exposure_close_request(&request_id, exposure_id);
        let SessionOutboundMessage::TunnelExposureCloseResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected tunnel.exposure.close.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn workspace_script_tunnel_open(
        &mut self,
        workspace_id: &str,
        script_name: &str,
        provider_id: &str,
    ) -> Result<paseo_protocol::WorkspaceScriptTunnelResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::workspace_script_tunnel_open_request(
            &request_id,
            workspace_id,
            script_name,
            provider_id,
        );
        let SessionOutboundMessage::WorkspaceScriptTunnelOpenResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected workspace.script.tunnel.open.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn workspace_script_tunnel_close(
        &mut self,
        workspace_id: &str,
        script_name: &str,
    ) -> Result<paseo_protocol::WorkspaceScriptTunnelResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message =
            crate::workspace_script_tunnel_close_request(&request_id, workspace_id, script_name);
        let SessionOutboundMessage::WorkspaceScriptTunnelCloseResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected workspace.script.tunnel.close.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn network_tunnel_create_ticket(
        &mut self,
    ) -> Result<paseo_protocol::NetworkTunnelCreateTicketResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::network_tunnel_create_ticket_request(&request_id);
        let SessionOutboundMessage::NetworkTunnelCreateTicketResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected network.tunnel.create_ticket.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn daemon_pairing_offer(
        &mut self,
    ) -> Result<paseo_protocol::DaemonGetPairingOfferResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::daemon_pairing_offer_request(&request_id);
        let SessionOutboundMessage::DaemonGetPairingOfferResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected daemon.get_pairing_offer.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn daemon_status(
        &mut self,
        include_providers: bool,
    ) -> Result<paseo_protocol::DaemonGetStatusResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::daemon_status_request(&request_id, include_providers);
        let SessionOutboundMessage::DaemonGetStatusResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected daemon.get_status.response from daemon",
            ));
        };
        Ok(*payload)
    }

    pub async fn daemon_tailscale_set(
        &mut self,
        enabled: bool,
        confirmed: Option<bool>,
    ) -> Result<paseo_protocol::DaemonTailscaleSetResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::daemon_tailscale_set_request(&request_id, enabled, confirmed);
        let SessionOutboundMessage::DaemonTailscaleSetResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected daemon.tailscale.set.response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// Fetch the legacy provider snapshot from hosts with `providerUsageList`.
    pub async fn provider_usage_list(&mut self) -> Result<ProviderUsageListResponse, ClientError> {
        let request_id = new_request_id();
        let message = crate::provider_usage_list_request(&request_id);
        let SessionOutboundMessage::ProviderUsageListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected provider.usage.list.response from daemon",
            ));
        };
        Ok(*payload)
    }

    /// Upstream `listUsageReports` against a host with `usageSources`: sends
    /// `usage.list_reports.request` and collects every
    /// `usage.list_reports.update` until `usage.list_reports.response`.
    /// A response `error` is returned as [`ClientError::Protocol`]. For hosts
    /// only offering legacy usage, use [`Self::provider_usage_list`].
    pub async fn list_usage_reports(
        &mut self,
        request: UsageListReportsRequestPayload,
    ) -> Result<Vec<UsageReportEntry>, ClientError> {
        if !self.supports_usage_reports() {
            return Err(ClientError::protocol("Update the host to see usage."));
        }
        if request.agent_id.is_some() && request.report_ids.is_some() {
            return Err(ClientError::protocol(
                "agentId and reportIds cannot be combined",
            ));
        }
        if !self.supports_usage_sources() {
            return Err(ClientError::protocol(
                "this host only offers legacy provider usage",
            ));
        }
        let request_id = request.request_id.clone();
        self.send(SessionInboundMessage::UsageListReports(Box::new(request)))
            .await?;
        let mut reports = Vec::new();
        loop {
            match self.next_response(&request_id).await? {
                SessionOutboundMessage::UsageListReportsUpdate { payload } => {
                    reports.push(*payload.report);
                }
                SessionOutboundMessage::UsageListReportsResponse { payload } => {
                    return match payload.error.into_option() {
                        Some(error) => Err(ClientError::protocol(error)),
                        None => Ok(reports),
                    };
                }
                _ => {
                    return Err(ClientError::protocol(
                        "expected usage.list_reports.update or usage.list_reports.response from daemon",
                    ));
                }
            }
        }
    }

    /// The host-assigned id from a subscribe response. On an owned connection
    /// every subscribe response must carry a non-empty id; a missing one is the
    /// protocol error upstream's client reconnects on ("The host omitted its
    /// subscription ID"). A legacy host strips the id, so `None` is accepted.
    pub fn accept_subscription_id(
        &self,
        subscription_id: Option<&str>,
    ) -> Result<Option<String>, ClientError> {
        accept_subscription_id_for(self.owned_subscriptions(), subscription_id)
    }

    /// Subscribe to catalog changes and return the initial snapshot or delta.
    /// As with `observe_timeline`, frames before the response are not kept.
    pub async fn observe_workspace_labels(
        &mut self,
        sync: Option<WorkspaceLabelSyncCursor>,
    ) -> Result<WorkspaceLabelListResponsePayload, ClientError> {
        if !self.supports_workspace_labels() {
            return Err(ClientError::protocol(
                "Update the host to use workspace labels.",
            ));
        }
        let request_id = new_request_id();
        let message =
            crate::workspace_label_list_request(&request_id, Some(self.subscribe_request()), sync);
        let SessionOutboundMessage::WorkspaceLabelListResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected workspace.label.list.response from daemon",
            ));
        };
        self.accept_subscription_id(payload.subscription_id.as_deref())?;
        Ok(*payload)
    }

    /// Read a queue snapshot or resume from a collection cursor. When subscribing,
    /// match `AgentQueueUpdate` frames from [`Self::next_session_message`] by the
    /// returned subscription ID. On a gap, resync without creating a second
    /// subscription. Release the ID with [`Self::release_subscription`].
    pub async fn agent_queue_sync(
        &mut self,
        agent_id: &str,
        subscribe: bool,
        sync: Option<SyncCursor>,
    ) -> Result<AgentQueueSyncResponsePayload, ClientError> {
        self.require_agent_message_queue()?;
        let request_id = new_request_id();
        let message = crate::agent_queue_sync_request(&request_id, agent_id, subscribe, sync);
        let SessionOutboundMessage::AgentQueueSyncResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected agent.queue.sync.response from daemon",
            ));
        };
        if subscribe && payload.error.is_null() {
            accept_subscription_id_for(true, payload.subscription_id.as_deref())?;
        }
        Ok(*payload)
    }

    /// Withdraw a waiting message. The reply includes the removed item on success.
    pub async fn agent_queue_withdraw(
        &mut self,
        agent_id: &str,
        message_id: &str,
    ) -> Result<AgentQueueWithdrawResponsePayload, ClientError> {
        self.require_agent_message_queue()?;
        let request_id = new_request_id();
        let message = crate::agent_queue_withdraw_request(&request_id, agent_id, message_id);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentQueueWithdrawResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.queue.withdraw.response from daemon",
            )),
        }
    }

    /// Request immediate delivery through the selected message.
    pub async fn agent_queue_promote(
        &mut self,
        agent_id: &str,
        message_id: &str,
        active_turn_behavior: ActiveTurnBehavior,
    ) -> Result<AgentQueuePromoteResponsePayload, ClientError> {
        self.require_agent_message_queue()?;
        let request_id = new_request_id();
        let message = crate::agent_queue_promote_request(
            &request_id,
            agent_id,
            message_id,
            active_turn_behavior,
        );
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentQueuePromoteResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.queue.promote.response from daemon",
            )),
        }
    }

    /// Subscribes this connection to the timelines of `agent_ids` and waits for
    /// the response. Returns `Ok(None)` when the connection takes no timeline
    /// subscription (a legacy host streams every timeline). An `rpc_error` is
    /// returned as [`ClientError::Rpc`]; callers may then rely on implicit
    /// delivery. Frames that arrive before the response are not kept.
    pub async fn observe_timeline(
        &mut self,
        agent_ids: Vec<String>,
    ) -> Result<Option<ObservedSubscription>, ClientError> {
        Ok(self
            .observe_timeline_with_cursors(agent_ids, None)
            .await?
            .map(|payload| ObservedSubscription {
                request_id: payload.request_id,
                subscription_id: payload.subscription_id,
            }))
    }

    /// Like [`Self::observe_timeline`], returning freshness and snapshots when supported.
    pub async fn observe_timeline_with_cursors(
        &mut self,
        agent_ids: Vec<String>,
        cursors: Option<BTreeMap<String, AgentTimelineCursor>>,
    ) -> Result<Option<paseo_protocol::SetAgentTimelineSubscriptionResponsePayload>, ClientError>
    {
        if !self.takes_timeline_subscriptions() {
            return Ok(None);
        }
        let request_id = new_request_id();
        let message = self.timeline_subscription_request(&request_id, agent_ids, cursors);
        let SessionOutboundMessage::AgentTimelineSetSubscriptionResponse { mut payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected agent.timeline.set_subscription.response from daemon",
            ));
        };
        payload.subscription_id =
            self.accept_subscription_id(payload.subscription_id.as_deref())?;
        Ok(Some(*payload))
    }

    /// Subscribes this connection to session `events` and waits for the
    /// response. Returns `Ok(None)` when the connection takes no event
    /// subscription for these events (see [`Self::events_subscription_request`]).
    pub async fn observe_events(
        &mut self,
        events: &[SessionEventSubscription],
        notifications: Option<bool>,
    ) -> Result<Option<ObservedSubscription>, ClientError> {
        let request_id = new_request_id();
        let Some(message) = self.events_subscription_request(&request_id, events, notifications)
        else {
            return Ok(None);
        };
        let response = self.request(message, &request_id).await?;
        let SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload } = response
        else {
            return Err(ClientError::protocol(
                "expected session.events.set_subscription.response from daemon",
            ));
        };
        let subscription_id = self.accept_subscription_id(payload.subscription_id.as_deref())?;
        Ok(Some(ObservedSubscription {
            request_id,
            subscription_id,
        }))
    }

    pub async fn invoke_plugin_rpc_output(
        &mut self,
        plugin_id: &str,
        method: &str,
        input: Option<Value>,
    ) -> Result<PluginRpcOutput, ClientError> {
        let request_id = new_request_id();
        self.send(SessionInboundMessage::PluginRpcInvoke(Box::new(
            PluginRpcInvokeRequestPayload {
                request_id: request_id.clone(),
                plugin_id: PluginId::new(plugin_id).map_err(ClientError::protocol)?,
                method: NonEmptyString::new(method).map_err(ClientError::protocol)?,
                input: input.map_or(OptionalNullable::Missing, OptionalNullable::Value),
            },
        )))
        .await?;
        let result = self
            .read_response_within(
                &request_id,
                Some(self.request_timeout),
                None,
                BinaryMode::Plugin,
            )
            .await;
        match self.note_transport(result)? {
            Reply::Binary(bytes) => Ok(PluginRpcOutput::Binary(bytes)),
            Reply::Session(SessionOutboundMessage::PluginRpcInvokeResponse { payload }) => {
                Ok(PluginRpcOutput::Json(match payload.output {
                    OptionalNullable::Missing => None,
                    OptionalNullable::Null => Some(Value::Null),
                    OptionalNullable::Value(value) => Some(value),
                }))
            }
            _ => Err(ClientError::protocol("expected plugin.rpc.invoke.response")),
        }
    }

    /// Release the returned ID with [Self::release_subscription].
    /// `None` omits input (JavaScript undefined). `Some(Value::Null)` sends null.
    pub async fn subscribe_plugin_rpc(
        &mut self,
        plugin_id: &str,
        method: &str,
        input: Option<Value>,
    ) -> Result<(String, PluginRpcReceiver), ClientError> {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::PluginRpcSubscribe(Box::new(PluginRpcSubscribeRequestPayload {
                request_id: request_id.clone(),
                plugin_id: PluginId::new(plugin_id).map_err(ClientError::protocol)?,
                method: NonEmptyString::new(method).map_err(ClientError::protocol)?,
                input: input.map_or(OptionalNullable::Missing, OptionalNullable::Value),
            }));
        let SessionOutboundMessage::PluginRpcSubscribeResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected plugin.rpc.subscribe.response",
            ));
        };
        let queue = SharedPluginQueue::default();
        self.plugin_subscriptions
            .insert(payload.subscription_id.clone(), queue.clone());
        Ok((
            payload.subscription_id.clone(),
            PluginRpcReceiver {
                id: payload.subscription_id,
                queue,
            },
        ))
    }

    /// Releases a host-owned subscription and waits for the echo. The host
    /// answers even for ids it does not know.
    pub async fn release_subscription(&mut self, subscription_id: &str) -> Result<(), ClientError> {
        let request_id = new_request_id();
        let response = self
            .request(
                subscription_release_request(&request_id, subscription_id),
                &request_id,
            )
            .await?;
        match response {
            SessionOutboundMessage::SubscriptionReleaseResponse { .. } => {
                if let Some(queue) = self.plugin_subscriptions.remove(subscription_id) {
                    queue.lock().unwrap().closed = true;
                }
                Ok(())
            }
            _ => Err(ClientError::protocol(
                "expected subscription.release.response from daemon",
            )),
        }
    }

    /// How many daemon frames this connection skipped because it could not
    /// decode them and they answered no request.
    pub fn unrecognized_frames(&self) -> u64 {
        self.unrecognized_frames
    }

    /// Whether the transport failed or the daemon closed the connection: every later request
    /// on this client fails, and only a new connection can reach the daemon again.
    pub fn is_closed(&self) -> bool {
        if let Some(shared) = &self.shared {
            return shared.is_closed();
        }
        self.writer.is_none()
    }

    /// Notes a failure of the connection itself (not of one request) in `result`.
    fn note_transport<T>(&mut self, result: Result<T, ClientError>) -> Result<T, ClientError> {
        if matches!(
            result,
            Err(ClientError::Closed { .. } | ClientError::Connect { .. })
        ) {
            self.disconnect();
        }
        result
    }

    /// Send a session message without waiting for a response. Used by
    /// streaming commands that interleave requests with unsolicited frames.
    pub async fn send(&mut self, message: SessionInboundMessage) -> Result<(), ClientError> {
        let result = self
            .write_message(WSInboundMessage::Session { message })
            .await;
        self.note_transport(result)
    }

    /// Upstream-only RPCs use the session route without extending the Rust daemon's inbound API.
    async fn plugin_update_request(
        &mut self,
        request_id: &str,
        message: paseo_protocol::PluginUpdateRequest,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let text = serde_json::json!({"type":"session","message":message}).to_string();
        let result = self.write_logical(LogicalMessage::Text(text)).await;
        self.note_transport(result)?;
        self.wait_for_response(request_id, Some(PLUGIN_SOURCE_TIMEOUT))
            .await
    }

    pub async fn preview_plugin_updates(
        &mut self,
    ) -> Result<Vec<paseo_protocol::PluginUpdatePreview>, ClientError> {
        let request_id = new_request_id();
        let message = paseo_protocol::PluginUpdateRequest::Preview {
            request_id: request_id.clone(),
            plugin_id: None,
            target: None,
        };
        match self.plugin_update_request(&request_id, message).await? {
            SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => Ok(payload.plugins),
            _ => Err(ClientError::protocol(
                "expected plugin.source.update.preview.response",
            )),
        }
    }

    pub async fn apply_plugin_updates(
        &mut self,
        proposals: Vec<serde_json::Value>,
    ) -> Result<Vec<paseo_protocol::PluginUpdateApply>, ClientError> {
        if proposals.is_empty() {
            return Err(ClientError::protocol(
                "expected at least one plugin update proposal",
            ));
        }
        let request_id = new_request_id();
        let message = paseo_protocol::PluginUpdateRequest::Apply {
            request_id: request_id.clone(),
            proposals,
        };
        match self.plugin_update_request(&request_id, message).await? {
            SessionOutboundMessage::PluginUpdateApplyResponse { payload } => Ok(payload.plugins),
            _ => Err(ClientError::protocol(
                "expected plugin.source.update.apply.response",
            )),
        }
    }

    /// Send an envelope ping without starting a session RPC.
    pub async fn send_ping(&mut self) -> Result<(), ClientError> {
        let result = self.write_message(WSInboundMessage::Ping).await;
        self.note_transport(result)
    }

    async fn write_message(&mut self, outbound: WSInboundMessage) -> Result<(), ClientError> {
        let text = encode_ws_inbound(&outbound).map_err(|error| {
            ClientError::protocol(format!("failed to encode daemon request: {error}"))
        })?;
        self.write_logical(LogicalMessage::Text(text)).await
    }

    /// Send one binary frame (a file-transfer frame) without waiting for anything.
    pub async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ClientError> {
        let result = self.write_binary(bytes).await;
        self.note_transport(result)
    }

    async fn write_binary(&mut self, bytes: Vec<u8>) -> Result<(), ClientError> {
        self.write_logical(LogicalMessage::Binary(bytes)).await
    }

    async fn fail_frames(&mut self, reason: &'static str) -> ClientError {
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        if self.shared.is_some() {
            return ClientError::protocol(reason);
        }
        self.reader.take();
        if let Some(mut writer) = self.writer.take() {
            let close = CloseFrame {
                code: 4003.into(),
                reason: reason.into(),
            };
            let _ = timeout(CLOSE_TIMEOUT, writer.send(Message::Close(Some(close)))).await;
        }
        ClientError::protocol(reason)
    }

    async fn write_logical(&mut self, message: LogicalMessage) -> Result<(), ClientError> {
        if let Some(shared) = &mut self.shared {
            return shared.write_logical(message).await;
        }
        if let Some(route) = &self.route {
            let Ok(messages) = route.wrap(message) else {
                return Err(self.fail_frames("Transport send failed").await);
            };
            for message in messages {
                self.write_carrier(message).await?;
            }
            return Ok(());
        }
        self.write_carrier(message).await
    }

    async fn write_carrier(&mut self, message: LogicalMessage) -> Result<(), ClientError> {
        let Ok(frames) = self.encoder.encode(message) else {
            return Err(self.fail_frames("Transport send failed").await);
        };
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        for frame in frames {
            let message = match frame {
                WireFrame::Text(text) => Message::text(text),
                WireFrame::Binary(bytes) => Message::binary(bytes),
            };
            writer.send(message).await.map_err(|error| {
                ClientError::connect(format!("failed to send daemon request: {error}"))
            })?;
        }
        Ok(())
    }

    async fn read_logical(&mut self) -> Result<Message, ClientError> {
        if let Some(shared) = &mut self.shared {
            return shared.read_logical().await;
        }
        loop {
            let reader = self
                .reader
                .as_mut()
                .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
            let incoming = reader
                .next()
                .await
                .ok_or_else(|| ClientError::closed("daemon closed the connection"))?
                .map_err(|error| {
                    ClientError::connect(format!("failed while reading daemon frames: {error}"))
                })?;
            let wire = match incoming {
                Message::Text(text) => WireFrame::Text(text.to_string()),
                Message::Binary(bytes) => WireFrame::Binary(bytes.to_vec()),
                control => return Ok(control),
            };
            let mut decoded = self.decoder.push(wire);
            if let Some(route) = &mut self.route
                && let Ok(Some(message)) = decoded
            {
                let Some(inner) = route.extract(message)? else {
                    continue;
                };
                decoded = route.decoder.push(inner);
            }
            match decoded {
                Ok(None) => continue,
                Ok(Some(LogicalMessage::Text(text))) => return Ok(Message::text(text)),
                Ok(Some(LogicalMessage::Binary(bytes))) => return Ok(Message::binary(bytes)),
                Err(_) => return Err(self.fail_frames("Invalid frame transport").await),
            }
        }
    }

    /// Upload a file to the daemon (upstream `uploadFile`): `file.upload.request`, then the
    /// bytes as `FileBegin`, 128 KiB `FileChunk`s and `FileEnd` binary frames, then the
    /// `file.upload.response`. Returns the stored file, which a message can attach (with
    /// `role: "image"` for an image).
    pub async fn upload_file(
        &mut self,
        file_name: &str,
        mime_type: &str,
        bytes: &[u8],
        modified_at: Option<&str>,
    ) -> Result<UploadedFileAttachment, ClientError> {
        if bytes.len() as u64 > MAX_UPLOAD_BYTES {
            return Err(ClientError::protocol(format!(
                "File exceeds the {MAX_UPLOAD_BYTES} byte upload limit ({} bytes)",
                bytes.len()
            )));
        }
        let file_name = NonEmptyString::new(file_name)
            .map_err(|_| ClientError::protocol("an uploaded file needs a file name"))?;
        let mime_type = NonEmptyString::new(mime_type)
            .map_err(|_| ClientError::protocol("an uploaded file needs a MIME type"))?;
        let request_id = new_request_id();
        let modified_at = modified_at
            .map(ToOwned::to_owned)
            .unwrap_or_else(iso8601_now);
        let size = bytes.len() as u64;
        self.send(SessionInboundMessage::FileUpload(Box::new(
            FileUploadRequestPayload {
                file_name: file_name.clone(),
                mime_type: mime_type.clone(),
                size,
                modified_at: modified_at.clone(),
                request_id: request_id.clone(),
            },
        )))
        .await?;
        let encode_error =
            |error: FileTransferEncodeError| ClientError::protocol(error.to_string());
        self.send_binary(
            encode_file_begin(
                &request_id,
                &FileBeginMetadata {
                    mime: mime_type.as_str().to_owned(),
                    size,
                    encoding: FileTransferEncoding::Binary,
                    modified_at,
                    revision: None,
                    file_name: Some(file_name.as_str().to_owned()),
                },
            )
            .map_err(encode_error)?,
        )
        .await?;
        for chunk in bytes.chunks(UPLOAD_CHUNK_BYTES) {
            self.send_binary(encode_file_chunk(&request_id, chunk).map_err(encode_error)?)
                .await?;
        }
        self.send_binary(encode_file_end(&request_id).map_err(encode_error)?)
            .await?;
        // The host answers once the whole file is stored, which for a large file can take
        // longer than a short connection default.
        let deadline = self.request_timeout.max(DEFAULT_REQUEST_TIMEOUT);
        match self.wait_for_response(&request_id, Some(deadline)).await? {
            SessionOutboundMessage::FileUploadResponse { payload } => {
                let payload = *payload;
                match (payload.file.into_option(), payload.error.into_option()) {
                    (Some(file), None) => Ok(file),
                    (_, Some(error)) => Err(ClientError::protocol(error)),
                    (None, None) => Err(ClientError::protocol(
                        "the daemon answered the upload without a file",
                    )),
                }
            }
            other => Err(ClientError::protocol(format!(
                "unexpected response to file.upload.request: {}",
                response_type_name(&other)
            ))),
        }
    }

    pub async fn list_commands(
        &mut self,
        request: paseo_protocol::ListCommandsRequest,
    ) -> Result<paseo_protocol::ListCommandsResponse, ClientError> {
        let id = request.request_id.clone();
        match self
            .request(crate::list_commands_request(request), &id)
            .await?
        {
            SessionOutboundMessage::ListCommandsResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected list_commands_response")),
        }
    }

    pub async fn directory_suggestions(
        &mut self,
        request: paseo_protocol::DirectorySuggestionsRequest,
    ) -> Result<paseo_protocol::DirectorySuggestionsResponse, ClientError> {
        let id = request.request_id.clone();
        match self
            .request(
                SessionInboundMessage::DirectorySuggestions(Box::new(request)),
                &id,
            )
            .await?
        {
            SessionOutboundMessage::DirectorySuggestionsResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected directory_suggestions_response",
            )),
        }
    }

    pub async fn list_provider_subagents(
        &mut self,
        parent_agent_id: &str,
    ) -> Result<paseo_protocol::ProviderSubagentListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::list_provider_subagents_request(&request_id, parent_agent_id);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::ProviderSubagentListResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.provider_subagents.list.response",
            )),
        }
    }

    /// Fetch a projected page, falling back to row limits on hosts without whole turns.
    pub async fn fetch_agent_timeline(
        &mut self,
        agent_id: &str,
        direction: Option<AgentTimelineDirection>,
        cursor: Option<AgentTimelineCursor>,
        limit: Option<u64>,
        whole_turns: bool,
    ) -> Result<paseo_protocol::FetchAgentTimelineResponsePayload, ClientError> {
        self.fetch_timeline_page(agent_id, direction, cursor, limit, whole_turns, false)
            .await
    }

    /// Read a bounded jump window before an exclusive cursor, retaining the live tail.
    pub async fn fetch_agent_timeline_window(
        &mut self,
        agent_id: &str,
        cursor: AgentTimelineCursor,
        limit: u64,
    ) -> Result<paseo_protocol::FetchAgentTimelineResponsePayload, ClientError> {
        self.fetch_timeline_page(
            agent_id,
            Some(AgentTimelineDirection::Before),
            Some(cursor),
            Some(limit),
            false,
            true,
        )
        .await
    }

    async fn fetch_timeline_page(
        &mut self,
        agent_id: &str,
        direction: Option<AgentTimelineDirection>,
        cursor: Option<AgentTimelineCursor>,
        limit: Option<u64>,
        whole_turns: bool,
        merge_window: bool,
    ) -> Result<paseo_protocol::FetchAgentTimelineResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::FetchAgentTimeline(Box::new(
            paseo_protocol::FetchAgentTimelineRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.to_owned(),
                direction,
                cursor,
                limit,
                projection: Some(paseo_protocol::AgentTimelineProjection::Projected),
                merge_window: merge_window.then_some(true),
                whole_turns: self.supports_whole_turn_timeline().then_some(whole_turns),
            },
        ));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::FetchAgentTimelineResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected fetch_agent_timeline_response",
            )),
        }
    }

    /// Requires a plugin session bound by the daemon.
    pub async fn append_agent_timeline_item(
        &mut self,
        agent_id: &str,
        item: paseo_protocol::AgentTimelineAppendItem,
    ) -> Result<paseo_protocol::AgentTimelineAppendResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::agent_timeline_append_request(&request_id, agent_id, item);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentTimelineAppendResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.timeline.append.response",
            )),
        }
    }

    pub async fn search_agent_timeline(
        &mut self,
        agent_id: &str,
        query: &str,
        cursor: Option<u64>,
    ) -> Result<paseo_protocol::AgentTimelineSearchResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::AgentTimelineSearch(Box::new(
            paseo_protocol::AgentTimelineSearchRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.to_owned(),
                query: query.to_owned(),
                cursor,
            },
        ));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentTimelineSearchResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.timeline.search.response",
            )),
        }
    }

    pub async fn list_agent_timeline_prompts(
        &mut self,
        agent_id: &str,
    ) -> Result<paseo_protocol::AgentTimelineListPromptsResponsePayload, ClientError> {
        if !self.supports_timeline_prompt_index() {
            return Err(ClientError::protocol(
                "server does not advertise agentTimelinePromptIndex",
            ));
        }
        let request_id = new_request_id();
        let message = SessionInboundMessage::AgentTimelineListPrompts(Box::new(
            paseo_protocol::AgentTimelineListPromptsRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.to_owned(),
            },
        ));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentTimelineListPromptsResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.timeline.list_prompts.response",
            )),
        }
    }

    pub async fn fetch_provider_subagent_timeline(
        &mut self,
        parent_agent_id: &str,
        subagent_id: &str,
        direction: Option<AgentTimelineDirection>,
        cursor: Option<AgentTimelineCursor>,
        limit: Option<u64>,
    ) -> Result<paseo_protocol::ProviderSubagentTimelineResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::fetch_provider_subagent_timeline_request(
            &request_id,
            parent_agent_id,
            subagent_id,
            direction,
            cursor,
            limit,
        );
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::ProviderSubagentTimelineResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.provider_subagents.timeline.get.response",
            )),
        }
    }

    pub async fn detach_agent(
        &mut self,
        agent_id: &str,
    ) -> Result<paseo_protocol::AgentActionAck, ClientError> {
        let request_id = new_request_id();
        let message = crate::detach_agent_request(&request_id, agent_id);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentDetachResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected agent.detach.response")),
        }
    }

    pub async fn list_background_work(
        &mut self,
        agent_id: &str,
    ) -> Result<paseo_protocol::AgentBackgroundWorkListResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = crate::list_background_work_request(&request_id, agent_id);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentBackgroundWorkListResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.background_work.list.response",
            )),
        }
    }

    pub async fn stop_background_work(
        &mut self,
        agent_id: &str,
        item_id: &str,
        stop_token: &str,
    ) -> Result<paseo_protocol::AgentBackgroundWorkStopResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message =
            crate::stop_background_work_request(&request_id, agent_id, item_id, stop_token);
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentBackgroundWorkStopResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol(
                "expected agent.background_work.stop.response",
            )),
        }
    }

    pub async fn archive_agent(
        &mut self,
        agent_id: &str,
    ) -> Result<paseo_protocol::AgentArchivedPayload, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::ArchiveAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.into(),
        };
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::AgentArchived { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected agent_archived")),
        }
    }

    pub async fn update_agent(
        &mut self,
        agent_id: &str,
        name: &str,
    ) -> Result<paseo_protocol::AgentActionAck, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::UpdateAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.into(),
            name: Some(name.into()),
            labels: None,
        };
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::UpdateAgentResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected update_agent_response")),
        }
    }

    /// Receive the next session message from the daemon, skipping non-session
    /// frames (pongs, binary frames). No timeout is applied here; callers wrap
    /// the call in their own deadline. Unlike `request`, this returns
    /// unsolicited frames such as subscription updates and agent stream events.
    /// An `rpc_error` frame is returned as [`ClientError::Rpc`]; it rejects one
    /// request only, and the connection remains readable afterwards.
    ///
    /// As upstream's client (`handleJsonPayload`), a frame this client cannot
    /// decode (invalid JSON, an unknown message type or enum value, a malformed
    /// message) is skipped with a warning that names only its type, and the
    /// connection stays open. When such a frame answers a request (a
    /// response-shaped message with a string `requestId`), it is returned as
    /// [`ClientError::InvalidResponse`] for that request instead.
    pub async fn next_session_message(&mut self) -> Result<SessionOutboundMessage, ClientError> {
        loop {
            if let Some(WSOutboundMessage::Session { message }) = self.next_frame().await? {
                return Ok(message);
            }
        }
    }

    /// Like [`Self::next_session_message`], but also report envelope pongs and
    /// other transport activity (`None` for a skipped frame). Cancellation is
    /// safe: partial reads live in the socket and decoding never yields.
    pub async fn next_frame(&mut self) -> Result<Option<WSOutboundMessage>, ClientError> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(Some(WSOutboundMessage::Session { message: event }));
        }
        self.read_live_frame().await
    }

    async fn read_live_frame(&mut self) -> Result<Option<WSOutboundMessage>, ClientError> {
        let result = async {
            let frame = self.read_logical().await?;
            match frame {
                Message::Text(text) => match self.read_outbound(text.as_str()) {
                    OutboundRead::Decoded(read) => {
                        if let WSOutboundMessage::Session {
                            message: SessionOutboundMessage::RpcError { payload },
                        } = read.data
                        {
                            return Err(ClientError::rpc(*payload));
                        }
                        if let WSOutboundMessage::Session { message } = &read.data
                            && self.route_plugin_event(message, text.len()).await?
                        {
                            return Ok(None);
                        }
                        return Ok(Some(read.data));
                    }
                    OutboundRead::Unrecognized(unrecognized) => {
                        if let Some(correlation) = unrecognized.correlation {
                            // The decode error is not included: it can quote payload values.
                            return Err(ClientError::InvalidResponse {
                                message: format!(
                                    "Response validation failed for {}",
                                    correlation.response_type
                                ),
                                request_id: correlation.request_id,
                                response_type: correlation.response_type,
                            });
                        }
                        self.unrecognized_frames = self.unrecognized_frames.saturating_add(1);
                    }
                },
                Message::Close(frame) => {
                    let detail = frame
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "daemon closed the connection".to_owned());
                    return Err(ClientError::closed(detail));
                }
                Message::Binary(bytes) => {
                    self.route_binary(&bytes, None).await?;
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
            Ok(None)
        }
        .await;
        self.note_transport(result)
    }

    pub async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let deadline = response_timeout(&message, self.request_timeout);
        self.request_with_deadline(message, request_id, deadline)
            .await
    }

    /// [`Self::request`] with its own deadline, for requests the host may take longer to
    /// answer than the connection's default (a provider launch, a live config change).
    pub async fn request_with_timeout(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        deadline: Duration,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.request_with_deadline(message, request_id, Some(deadline))
            .await
    }

    async fn request_with_deadline(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        deadline: Option<Duration>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let mode = if matches!(message, SessionInboundMessage::PluginRpcInvoke(_)) {
            BinaryMode::Plugin
        } else {
            BinaryMode::None
        };
        self.send(message).await?;
        let result = self
            .read_response_within(request_id, deadline, None, mode)
            .await;
        self.note_transport(result)?.session()
    }

    /// Waits for the next session message correlated with `request_id`
    /// (`payload.requestId`), skipping unrelated frames. An `rpc_error` is
    /// returned as [`ClientError::Rpc`].
    async fn next_response(
        &mut self,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.wait_for_response(request_id, Some(self.request_timeout))
            .await
    }

    async fn wait_for_response(
        &mut self,
        request_id: &str,
        deadline: Option<Duration>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let result = self
            .read_response_within(request_id, deadline, None, BinaryMode::None)
            .await;
        self.note_transport(result)?.session()
    }

    async fn read_response_within(
        &mut self,
        request_id: &str,
        deadline: Option<Duration>,
        mut on_progress: Option<&mut (dyn FnMut(DaemonUpdatePhase) + Send)>,
        mode: BinaryMode,
    ) -> Result<Reply, ClientError> {
        let mut transfer = None;
        let timed_out = || ClientError::Timeout {
            message: format!("daemon request {request_id} timed out"),
        };
        let mut file_deadline = None;
        let deadline = if matches!(mode, BinaryMode::File(_)) {
            file_deadline = deadline.and_then(deadline_after);
            None
        } else {
            deadline
        };
        let response = async {
            loop {
                let frame = match file_deadline {
                    Some(at) => tokio::time::timeout_at(at, self.read_logical())
                        .await
                        .map_err(|_| timed_out())??,
                    None => self.read_logical().await?,
                };
                match frame {
                    Message::Text(text) => {
                        let read = self.read_outbound(text.as_str());
                        let message =
                            match classify_response_frame(text.as_str(), request_id, read)? {
                                ResponseFrame::Matched(message) => message,
                                ResponseFrame::Event(event) => {
                                    if self.route_plugin_event(&event, text.len()).await? {
                                        continue;
                                    }
                                    if let (
                                        Some(callback),
                                        SessionOutboundMessage::DaemonUpdateProgress { payload },
                                    ) = (&mut on_progress, &event)
                                    {
                                        callback(payload.phase);
                                    } else {
                                        self.pending_events.push_back(event);
                                    }
                                    continue;
                                }
                                ResponseFrame::Unrelated => continue,
                            };
                        if let SessionOutboundMessage::RpcError { payload } = message {
                            let payload = *payload;
                            return Err(ClientError::rpc(payload));
                        }
                        return Ok(Reply::Session(message));
                    }
                    Message::Close(frame) => {
                        let detail = frame
                            .map(|frame| frame.reason.to_string())
                            .filter(|reason| !reason.is_empty())
                            .unwrap_or_else(|| "daemon closed the connection".to_owned());
                        return Err(ClientError::closed(detail));
                    }
                    Message::Binary(bytes) => {
                        if let BinaryMode::File(limit) = mode
                            && bytes.first().is_some_and(|&op| {
                                paseo_protocol::FileTransferOpcode::from_byte(op).is_some()
                            })
                        {
                            let frame = paseo_protocol::decode_file_transfer_frame(&bytes)
                                .ok_or_else(|| {
                                    ClientError::protocol("invalid file transfer frame")
                                })?;
                            if frame.request_id() == request_id {
                                if let Some(file) = FileBytes::receive(&mut transfer, frame, limit)?
                                {
                                    return Ok(Reply::File(file));
                                }
                                // Only progress on this download renews the idle timeout.
                                file_deadline = deadline_after(self.request_timeout);
                            }
                            continue;
                        }
                        if let Some(output) = self
                            .route_binary(
                                &bytes,
                                matches!(mode, BinaryMode::Plugin).then_some(request_id),
                            )
                            .await?
                        {
                            return Ok(Reply::Binary(output));
                        }
                    }
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                }
            }
        };
        match deadline {
            Some(duration) => timeout(duration, response).await.map_err(|_| timed_out())?,
            None => response.await,
        }
    }

    pub async fn close(mut self) {
        if self.shared.is_some() {
            return;
        }
        if let Some(writer) = self.writer.take() {
            transport::close(writer, self.route.take()).await;
        }
    }

    fn disconnect(&mut self) {
        if let Some(shared) = &mut self.shared {
            shared.disconnect();
            return;
        }
        self.reader.take();
        if let Some(writer) = self.writer.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            drop(runtime.spawn(transport::close(writer, self.route.take())));
        }
    }
}

/// An absolute deadline `duration` from now, or `None` when `Instant::checked_add`
/// overflows. `None` waits without a deadline, matching `tokio::time::timeout`.
fn deadline_after(duration: Duration) -> Option<tokio::time::Instant> {
    tokio::time::Instant::now().checked_add(duration)
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// What a pending [`DaemonClient::request`] does with one daemon text frame.
enum ResponseFrame {
    /// The frame answers the pending request.
    Matched(SessionOutboundMessage),
    Event(SessionOutboundMessage),
    /// The frame answers another request or uses an envelope type
    /// from a newer daemon; keep waiting.
    Unrelated,
}

/// Upstream `uploadFile`'s default chunk size.
pub const UPLOAD_CHUNK_BYTES: usize = 128 * 1024;
/// The largest file [`DaemonClient::upload_file`] sends: upstream's daemon reads uploaded
/// images back up to 50 MiB (`MAX_UPLOADED_IMAGE_BYTES`).
pub const MAX_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;

fn response_type_name(message: &SessionOutboundMessage) -> String {
    serde_json::to_value(message)
        .ok()
        .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The current UTC time as an ISO-8601 string with milliseconds (JavaScript `toISOString`).
fn iso8601_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let seconds = now.as_secs();
    let days = seconds / 86_400;
    let time = seconds % 86_400;
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

/// The daemon starts the provider's CLI and reads the whole conversation first.
pub const IMPORT_TIMEOUT: Duration = Duration::from_secs(100);

fn response_timeout(message: &SessionInboundMessage, default: Duration) -> Option<Duration> {
    match message {
        // Upstream waits for queued checkout and teardown until the response or disconnect.
        SessionInboundMessage::ArchiveWorkspace { .. }
        | SessionInboundMessage::ProjectRemove(_) => None,
        SessionInboundMessage::PluginSourceInstall(_)
        | SessionInboundMessage::PluginDirectoryInstall(_)
        | SessionInboundMessage::PluginSourceUpdatePreview(_)
        | SessionInboundMessage::PluginSourceUpdateApply(_) => Some(PLUGIN_SOURCE_TIMEOUT),
        // The workspace lane must wait for filesystem work that outlives a socket timeout.
        SessionInboundMessage::FsEntryDuplicate(_) | SessionInboundMessage::FsEntryDelete(_) => {
            None
        }
        SessionInboundMessage::AgentForkContext { .. } => Some(Duration::from_secs(15)),
        SessionInboundMessage::FetchRecentProviderSessions(_) => Some(Duration::from_secs(100)),
        SessionInboundMessage::PushUnregister { .. } => Some(Duration::from_secs(2)),
        SessionInboundMessage::DaemonUpdate { .. } => Some(Duration::from_secs(300)),
        // Parallel gh lists can take 30s, plus checkout resolution and transport.
        SessionInboundMessage::ForgeSearch(_) => Some(default.max(Duration::from_secs(60))),
        _ => Some(default),
    }
}

/// Classifies a text frame received while `request_id` is pending.
///
/// Upstream rejects a pending request with `DaemonProtocolError` ("Response
/// validation failed for ...") when its correlated response fails validation.
/// A frame that cannot be correlated at all (invalid JSON, no envelope or
/// session message type, or a response-shaped message without a request id) is
/// skipped as upstream does: it may answer another caller, and the pending
/// request still ends with its own response or timeout. Queue events for the
/// session reader and skip responses to other requests.
fn classify_response_frame(
    text: &str,
    request_id: &str,
    read: OutboundRead,
) -> Result<ResponseFrame, ClientError> {
    // Same normalization as the protocol readers: upstream can send lone surrogate escapes.
    let Ok(value) = paseo_protocol::json::parse_wire_json(text) else {
        return Ok(ResponseFrame::Unrelated);
    };
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return Ok(ResponseFrame::Unrelated);
    }
    let message = value.get("message");
    let Some(message_type) = message
        .and_then(|message| message.get("type"))
        .and_then(Value::as_str)
    else {
        return Ok(ResponseFrame::Unrelated);
    };
    let frame_request_id = message
        .and_then(|message| message.get("payload"))
        .and_then(|payload| payload.get("requestId"));
    let decoded = match read {
        OutboundRead::Decoded(read) => Ok(read.data),
        OutboundRead::Unrecognized(frame) => Err(frame.error),
    };
    match frame_request_id {
        Some(Value::String(id)) if id == request_id => {
            let outbound = decoded.map_err(|error| {
                ClientError::protocol(format!(
                    "Response validation failed for {message_type}: {}",
                    error.message
                ))
            })?;
            match outbound {
                WSOutboundMessage::Session {
                    message: progress @ SessionOutboundMessage::DaemonUpdateProgress { .. },
                } => Ok(ResponseFrame::Event(progress)),
                // The subscription and the direct reply share the permission id.
                WSOutboundMessage::Session {
                    message: SessionOutboundMessage::AgentPermissionResolved { payload },
                } if payload.subscription_id.is_some() => Ok(ResponseFrame::Event(
                    SessionOutboundMessage::AgentPermissionResolved { payload },
                )),
                WSOutboundMessage::Session { message } => Ok(ResponseFrame::Matched(message)),
                WSOutboundMessage::Pong
                | WSOutboundMessage::HelloChallenge { .. }
                | WSOutboundMessage::HelloRejected { .. } => Ok(ResponseFrame::Unrelated),
            }
        }
        // Events such as agent_permission_resolved carry their own requestId.
        // Pong and streaming usage updates are replies without a response suffix.
        _ if !is_response_message_type(message_type)
            && !matches!(
                message_type,
                "pong" | "usage.list_reports.update" | "daemon.update.progress"
            ) =>
        {
            Ok(match decoded {
                Ok(WSOutboundMessage::Session { message }) => ResponseFrame::Event(message),
                _ => ResponseFrame::Unrelated,
            })
        }
        Some(Value::String(id))
            if message_type == "subscription.release.response"
                && id.starts_with(OVERFLOW_RELEASE_PREFIX) =>
        {
            Ok(match decoded {
                Ok(WSOutboundMessage::Session { message }) => ResponseFrame::Event(message),
                _ => ResponseFrame::Unrelated,
            })
        }
        _ => Ok(ResponseFrame::Unrelated),
    }
}

pub fn new_request_id() -> String {
    Uuid::new_v4().to_string()
}

/// Upstream `info.features?.ownedSubscriptions === true`.
fn server_owns_subscriptions(server_info: &ServerInfoStatusPayload) -> bool {
    server_feature(server_info, OWNED_SUBSCRIPTIONS_FEATURE)
}

/// Upstream `info.features?.<feature> === true`.
fn server_feature(server_info: &ServerInfoStatusPayload, feature: &str) -> bool {
    server_info
        .features
        .as_ref()
        .and_then(|features| features.get(feature))
        == Some(&Value::Bool(true))
}

/// Upstream `server_info.features?.terminalsSurviveRestart === true`.
pub fn supports_terminal_keep(server_info: &ServerInfoStatusPayload) -> bool {
    server_feature(server_info, "terminalsSurviveRestart")
}

fn accept_subscription_id_for(
    owned: bool,
    subscription_id: Option<&str>,
) -> Result<Option<String>, ClientError> {
    match subscription_id.filter(|id| !id.is_empty()) {
        Some(id) => Ok(Some(id.to_owned())),
        None if owned => Err(ClientError::protocol(OMITTED_SUBSCRIPTION_ID)),
        None => Ok(None),
    }
}

/// `agent.timeline.set_subscription.request` for `agent_ids`, without cursors.
pub fn timeline_subscription_request(
    request_id: &str,
    agent_ids: Vec<String>,
) -> SessionInboundMessage {
    build_timeline_subscription_request(request_id, agent_ids, None)
}

fn build_timeline_subscription_request(
    request_id: &str,
    agent_ids: Vec<String>,
    cursors: Option<BTreeMap<String, AgentTimelineCursor>>,
) -> SessionInboundMessage {
    SessionInboundMessage::AgentTimelineSetSubscription(Box::new(
        SetAgentTimelineSubscriptionRequestPayload {
            request_id: request_id.to_owned(),
            agent_ids,
            cursors,
        },
    ))
}

/// `session.events.set_subscription.request` for `events`. Prefer
/// [`DaemonClient::events_subscription_request`], which applies the legacy
/// host rules.
pub fn events_subscription_request(
    request_id: &str,
    events: Vec<SessionEventSubscription>,
    notifications: Option<bool>,
) -> SessionInboundMessage {
    SessionInboundMessage::SessionEventsSetSubscription(Box::new(
        SessionEventsSetSubscriptionRequestPayload {
            request_id: request_id.to_owned(),
            events,
            notifications,
        },
    ))
}

/// Register a browser host and receive an id for `subscription.release.request`.
pub fn browser_host_register_request(
    request_id: &str,
    host: paseo_protocol::BrowserHostCapability,
) -> SessionInboundMessage {
    SessionInboundMessage::BrowserHostRegisterRequest(Box::new(
        host.into_request(request_id.to_owned()),
    ))
}

/// `subscription.release.request` for a host-assigned subscription id.
pub fn subscription_release_request(
    request_id: &str,
    subscription_id: &str,
) -> SessionInboundMessage {
    SessionInboundMessage::SubscriptionRelease {
        request_id: request_id.to_owned(),
        subscription_id: subscription_id.to_owned(),
    }
}

fn subscribe_request_for(server_info: &ServerInfoStatusPayload) -> SubscribeRequest {
    SubscribeRequest {
        subscription_id: (!server_owns_subscriptions(server_info))
            .then(|| format!("{LEGACY_SUBSCRIPTION_PREFIX}{}", Uuid::new_v4())),
    }
}

fn get_or_create_client_id(home: &Path, identity: &ClientIdentity) -> Result<String, ClientError> {
    let display_name_string = client_display_name(identity);
    let display_name = display_name_string.as_str();
    ensure_private_directory(home).map_err(|error| {
        ClientError::connect(format!(
            "failed to prepare {display_name} client state in {}: {error}",
            home.display()
        ))
    })?;
    let path = home.join(identity.client_id_file_name.as_str());
    match fs::read_to_string(&path) {
        Ok(existing) => {
            let normalized = existing.trim();
            if !normalized.is_empty() {
                return Ok(normalized.to_owned());
            }
        }
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(ClientError::connect(format!(
                "failed to read {display_name} client id at {}: {error}",
                path.display()
            )));
        }
        Err(_) => {}
    }

    let generated = format!("cid_{}", Uuid::new_v4().simple());
    match write_new_private_file_atomic(&path, generated.as_bytes()) {
        Ok(()) => Ok(generated),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(&path).map_err(|read_error| {
                ClientError::connect(format!(
                    "failed to read {display_name} client id at {}: {read_error}",
                    path.display()
                ))
            })?;
            let normalized = existing.trim();
            if normalized.is_empty() {
                Err(ClientError::connect(format!(
                    "{display_name} client id at {} is empty",
                    path.display()
                )))
            } else {
                Ok(normalized.to_owned())
            }
        }
        Err(error) => Err(ClientError::connect(format!(
            "failed to write {display_name} client id at {}: {error}",
            path.display()
        ))),
    }
}

impl DaemonClient {
    /// Report validation once, before either reader decides how to route the frame.
    fn read_outbound(&self, text: &str) -> OutboundRead {
        use paseo_protocol::WirePathSegment;

        let result = read_ws_outbound_lenient(text);
        let warning = match &result {
            OutboundRead::Decoded(read) if !read.skipped.is_empty() => {
                let value = paseo_protocol::json::parse_wire_json(text).ok();
                let kind = value
                    .as_ref()
                    .and_then(|v| v.pointer("/message/type").or_else(|| v.get("type")))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let skipped = read
                    .skipped
                    .iter()
                    .map(|path| {
                        path.iter()
                            .map(|segment| match segment {
                                WirePathSegment::Key(key) => key.clone(),
                                WirePathSegment::Index(index) => index.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "paseo: Skipped message elements this client does not recognize (msgType={kind}, skipped={skipped})"
                )
            }
            // Invalid JSON never reaches upstream schema validation.
            OutboundRead::Unrecognized(frame)
                if frame.envelope_type.is_some()
                    || paseo_protocol::json::parse_wire_json(text).is_ok() =>
            {
                let kind = frame
                    .correlation
                    .as_ref()
                    .map(|id| id.response_type.as_str())
                    .or(frame.envelope_type.as_deref())
                    .unwrap_or("unknown");
                format!(
                    "paseo: Message validation failed (msgType={kind}, error={})",
                    frame.error
                )
            }
            _ => return result,
        };
        if let Some(sink) = &self.warning_sink {
            sink(&warning);
        } else {
            eprintln!("{warning}");
        }
        result
    }
}

/// What a client signs in with.
#[derive(Default)]
struct Proof {
    auth: Option<HelloAuth>,
    device: Option<DeviceKey>,
    invite: Option<String>,
}

fn resolve_proof(
    endpoint: &crate::DaemonEndpoint,
    identity: &ClientIdentity,
    home: &Path,
) -> Result<Proof, ClientError> {
    let invite = match &identity.entered {
        Some(Entered::Invite(invite)) => Some(invite.clone()),
        Some(Entered::Password(_)) => None,
        None => endpoint.invite.clone(),
    };
    // An invitation is for an account of its own, not for the owner of this machine.
    let auth = resolve_auth(endpoint, identity, home)
        .filter(|auth| invite.is_none() || matches!(auth, HelloAuth::Password { .. }));
    let proves = match &auth {
        None => true,
        Some(HelloAuth::Password { .. }) => invite.is_some() || identity.enroll_device,
        Some(HelloAuth::LocalCredential { .. } | HelloAuth::Plugin { .. }) => false,
    };
    let device = match proves.then(|| DeviceKey::load_or_create(home)).transpose() {
        Ok(device) => device,
        Err(error) if invite.is_some() => {
            return Err(ClientError::connect(format!(
                "failed to read the key of this device: {error}"
            )));
        }
        // Open daemons and those that know the password take the client without it.
        Err(error) => {
            if let Some(warn) = &identity.warning_sink {
                warn(&format!("failed to read the key of this device: {error}"));
            }
            None
        }
    };
    Ok(Proof {
        auth,
        device,
        invite,
    })
}

pub(crate) fn resolve_auth(
    endpoint: &crate::DaemonEndpoint,
    identity: &ClientIdentity,
    home: &Path,
) -> Option<HelloAuth> {
    match &identity.entered {
        Some(Entered::Password(password)) => {
            return Some(HelloAuth::Password {
                password: password.clone(),
            });
        }
        Some(Entered::Invite(_)) => return None,
        None => {}
    }
    if let Some(password) = endpoint
        .password
        .iter()
        .chain(&identity.password)
        .find(|p| !p.is_empty())
    {
        return Some(HelloAuth::Password {
            password: password.clone(),
        });
    }
    let listen = crate::read_running_lock(home).ok()?.listen?;
    if !crate::endpoint_matches_published_listen(endpoint, &listen) {
        return None;
    }
    paseo_core::auth::read_local_credential(home).map(|token| HelloAuth::LocalCredential { token })
}

fn advertised_codecs(identity: &ClientIdentity, local: bool) -> Vec<String> {
    supported_frame_codecs()
        .iter()
        .filter(|codec| {
            identity
                .frame_codecs
                .as_ref()
                .map_or(!local, |list| list.iter().any(|v| v == **codec))
        })
        .map(|codec| (*codec).to_owned())
        .collect()
}

fn negotiated_frames(info: &ServerInfoStatusPayload, offered: &[String]) -> FrameTransportConfig {
    let Some(features) = &info.features else {
        return FrameTransportConfig::plain();
    };
    FrameTransportConfig {
        chunking: features.binary_chunking_v1 == Some(true),
        codec: select_frame_codec(
            features.frame_codecs.as_deref().unwrap_or_default(),
            offered,
        ),
        ..FrameTransportConfig::plain()
    }
}

fn upstream_hello(
    client_id: &str,
    identity: &ClientIdentity,
    proof: &Proof,
    codecs: &[String],
) -> WSInboundMessage {
    let info = client_info(identity);
    let device = proof.device.as_ref().map(|key| {
        Box::new(HelloDevice {
            alg: DeviceKeyAlgorithm::Ed25519,
            public_key_b64: key.public_key_b64().to_owned(),
            label: info.name.clone(),
        })
    });
    let mut capabilities = default_capabilities(identity, codecs);
    if device.is_some() {
        capabilities
            .extra
            .insert("device_auth".to_owned(), Value::Bool(true));
    }
    WSInboundMessage::Hello {
        device,
        invite: proof.invite.clone().map(InviteToken),
        session_permissions: None,
        routed: None,
        host_link: None,
        producer: None,
        client_id: NonEmptyString::new(client_id).unwrap_or_else(|_| {
            panic!(
                "generated {display_name} client ids are non-empty",
                display_name = client_display_name(identity)
            )
        }),
        client_type: identity.client_type,
        protocol_version: WS_PROTOCOL_VERSION,
        auth: proof.auth.clone(),
        app_version: Some(identity.app_version.clone()),
        client_info: Some(Box::new(info)),
        capabilities: Some(Box::new(capabilities)),
    }
}

fn client_info(identity: &ClientIdentity) -> HelloClientInfo {
    HelloClientInfo {
        name: hostname_for_client_info().and_then(|name| MaxUtf16String::<128>::new(name).ok()),
        platform: Some(client_platform()),
        app_kind: MaxUtf16String::<32>::new(identity.app_kind.clone()).ok(),
        os_name: os_name().and_then(|name| MaxUtf16String::<48>::new(name).ok()),
        os_version: None,
        device_model: None,
        browser_name: None,
    }
}

fn hostname_for_client_info() -> Option<String> {
    let hostname = NativePidLockSystem.hostname();
    let trimmed = hostname.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_local = if trimmed.to_ascii_lowercase().ends_with(".local") {
        &trimmed[..trimmed.len().saturating_sub(".local".len())]
    } else {
        trimmed
    };
    let normalized = without_local.trim();
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

fn client_platform() -> HelloClientPlatform {
    if cfg!(target_os = "macos") {
        HelloClientPlatform::Macos
    } else if cfg!(target_os = "linux") {
        HelloClientPlatform::Linux
    } else if cfg!(target_os = "windows") {
        HelloClientPlatform::Windows
    } else {
        HelloClientPlatform::Unknown
    }
}

fn os_name() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("macOS")
    } else if cfg!(target_os = "linux") {
        Some("Linux")
    } else if cfg!(target_os = "windows") {
        Some("Windows")
    } else {
        None
    }
}

fn default_capabilities(identity: &ClientIdentity, codecs: &[String]) -> HelloCapabilities {
    let mut extra = BTreeMap::new();
    for key in [
        "plugin_binary_payloads",
        "agent_active_turn_behaviors",
        // Replays are routed by `TerminalStreamRouter` (upstream `CLIENT_CAPS.terminalChunkedReplay`).
        "terminal_chunked_replay",
        OWNED_SUBSCRIPTIONS_CAPABILITY,
        "projected_subagent_timeline",
        "workspace_setup_blocked",
        "workspace_setup_observation",
        "workspace_waiting_status",
        WORKSPACE_ARCHIVE_WARNINGS_CAPABILITY,
        paseo_protocol::PROJECTLESS_WORKSPACES_CAPABILITY,
    ] {
        extra.insert(key.to_owned(), Value::Bool(true));
    }
    HelloCapabilities {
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
        // Keep replacement/refetch behavior until the caller handles rewind deltas.
        timeline_rewind_operations: identity.timeline_rewind_operations.then_some(true),
        timeline_notifications: Some(true),
        plugin_timeline_items: Some(true),
        timeline_provider_switches: Some(true),
        background_agents: Some(true),
        browser_host: None,
        binary_chunking_v1: Some(true),
        frame_codecs: (!codecs.is_empty()).then(|| codecs.to_vec()),
        extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type FakeSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn framed_pair(compression: bool) -> (DaemonClient, FakeSocket) {
        use paseo_protocol::frame_transport::DEFAULT_FRAME_BYTES;
        use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        if compression {
            identity.frame_codecs = Some(vec!["deflate-raw".to_owned()]);
        }
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            let config = WebSocketConfig::default().max_frame_size(Some(DEFAULT_FRAME_BYTES));
            let mut socket = tokio_tungstenite::accept_async_with_config(stream, Some(config))
                .await
                .unwrap();
            let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["capabilities"]["binary_chunking_v1"], true);
            if compression {
                assert_eq!(
                    hello["capabilities"]["frame_codecs"],
                    serde_json::json!(["deflate-raw"])
                );
            }
            let mut info: Value = serde_json::from_str(&SERVER_INFO_FRAME).unwrap();
            info["message"]["payload"]["features"] = serde_json::json!({
                "binaryChunkingV1": true, "frameCodecs": ["deflate-raw"]
            });
            socket.send(Message::text(info.to_string())).await.unwrap();
            socket
        };
        let (client, socket) = tokio::join!(
            DaemonClient::connect(&listen, home.path(), TEST_TIMEOUT, &identity),
            accept
        );
        (client.unwrap(), socket)
    }

    #[tokio::test]
    async fn negotiated_frames_reassemble_pending_reply_and_decompress_next_event() {
        use paseo_protocol::frame_transport::{
            FrameEncoder, FrameTransportConfig, LogicalMessage, WireFrame,
        };
        let (mut client, mut socket) = framed_pair(true).await;
        let encoder = FrameEncoder::new(FrameTransportConfig {
            chunking: true,
            codec: Some("deflate-raw".to_owned()),
            max_frame_bytes: 48,
            ..FrameTransportConfig::plain()
        });
        let serve = async {
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            let event = format!("{}{}", ACTIVITY_LOG_FRAME.trim(), " ".repeat(4096));
            for (text, compressed) in [(pong(REQUEST_ID), false), (event, true)] {
                let frames = encoder.encode(LogicalMessage::Text(text)).unwrap();
                assert!(frames.len() > 1);
                for frame in frames {
                    let WireFrame::Binary(bytes) = frame else {
                        panic!("expected envelope")
                    };
                    assert_eq!(bytes[3] & 4 != 0, compressed);
                    socket.send(Message::binary(bytes)).await.unwrap();
                }
            }
        };
        let (reply, ()) = tokio::join!(client.request(ping(), REQUEST_ID), serve);
        assert!(matches!(
            reply.unwrap(),
            SessionOutboundMessage::Pong { .. }
        ));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::ActivityLog { .. }
        ));
    }

    #[tokio::test]
    async fn large_client_request_uses_negotiated_chunking_at_default_budget() {
        use paseo_protocol::frame_transport::DEFAULT_FRAME_BYTES;
        let (mut client, mut socket) = framed_pair(false).await;
        let request = SessionInboundMessage::Ping {
            request_id: "a".repeat(DEFAULT_FRAME_BYTES),
            client_sent_at: None,
        };
        let receive = async {
            for flags in [1, 2] {
                let Message::Binary(bytes) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected binary chunk")
                };
                assert_eq!(&bytes[..4], &[0x31, 1, 0, flags]);
                if flags == 1 {
                    assert_eq!(bytes.len(), DEFAULT_FRAME_BYTES);
                }
            }
        };
        let (sent, ()) = timeout(TEST_TIMEOUT, async {
            tokio::join!(client.send(request), receive)
        })
        .await
        .unwrap();
        sent.unwrap();
    }

    #[tokio::test]
    async fn encoder_failure_closes_with_send_failure() {
        let (mut client, mut socket) = framed_pair(false).await;
        client.encoder = FrameEncoder::new(FrameTransportConfig {
            max_message_bytes: 1,
            ..FrameTransportConfig::plain()
        });
        assert!(matches!(
            client.send_binary(vec![0, 1]).await,
            Err(ClientError::Protocol { .. })
        ));
        let Some(Ok(Message::Close(Some(close)))) =
            timeout(TEST_TIMEOUT, socket.next()).await.unwrap()
        else {
            panic!("expected close frame");
        };
        assert_eq!(u16::from(close.code), 4003);
        assert_eq!(close.reason.as_str(), "Transport send failed");
    }

    #[tokio::test]
    async fn invalid_frame_envelope_fails_pending_request_and_closes_transport() {
        let (mut client, mut socket) = framed_pair(false).await;
        socket
            .send(Message::binary(vec![0x31, 1, 0]))
            .await
            .unwrap();
        assert!(matches!(
            client.request(ping(), REQUEST_ID).await,
            Err(ClientError::Protocol { .. })
        ));
        assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
        let Some(Ok(Message::Close(Some(close)))) =
            timeout(TEST_TIMEOUT, socket.next()).await.unwrap()
        else {
            panic!("expected close frame")
        };
        assert_eq!(u16::from(close.code), 4003);
        assert_eq!(close.reason.as_str(), "Invalid frame transport");
    }

    #[test]
    fn hello_auth_and_remote_capabilities() {
        let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1", "id");
        identity.password = Some("caller-secret".into());
        assert!(!format!("{identity:?}").contains("caller-secret"));
        let endpoint =
            crate::parse_daemon_endpoint("tcp://example.invalid:1234?password=query").unwrap();
        let home = tempfile::tempdir().unwrap();
        let hello = |auth| {
            let proof = Proof {
                auth,
                ..Default::default()
            };
            serde_json::to_value(upstream_hello(
                "id",
                &identity,
                &proof,
                &advertised_codecs(&identity, endpoint.local),
            ))
            .unwrap()
        };
        let password = hello(resolve_auth(&endpoint, &identity, home.path()));
        assert_eq!(
            password["auth"],
            serde_json::json!({"kind":"password","password":"query"})
        );
        assert_eq!(
            password["capabilities"]["frame_codecs"],
            serde_json::json!(["deflate-raw"])
        );
        let local = hello(Some(HelloAuth::LocalCredential {
            token: "token".into(),
        }));
        assert_eq!(
            local["auth"],
            serde_json::json!({"kind":"localCredential","token":"token"})
        );
        assert!(advertised_codecs(&identity, true).is_empty());
    }
    fn hello_json(identity: &ClientIdentity) -> serde_json::Value {
        serde_json::to_value(upstream_hello("client-1", identity, &Proof::default(), &[]))
            .expect("hello serializes")
    }

    #[test]
    fn hello_uses_the_caller_client_type_and_app_kind() {
        let cli = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        let desktop =
            ClientIdentity::new(ClientType::Browser, "desktop", "1.0.0", "desktop-client-id");

        let cli_hello = hello_json(&cli);
        assert_eq!(cli_hello["clientType"], "cli");
        assert_eq!(cli_hello["clientInfo"]["appKind"], "cli");

        let desktop_hello = hello_json(&desktop);
        assert_eq!(desktop_hello["clientType"], "browser");
        assert_eq!(desktop_hello["clientInfo"]["appKind"], "desktop");
    }

    #[test]
    fn hello_advertises_owned_subscriptions() {
        let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        assert_eq!(
            hello_json(&identity)["capabilities"]["owned_subscriptions"],
            true
        );
    }

    fn server_info_with_features(features: serde_json::Value) -> ServerInfoStatusPayload {
        let mut payload = serde_json::json!({
            "status": "server_info",
            "protocolVersion": 1,
            "serverId": "srv_1",
        });
        if !features.is_null() {
            payload["features"] = features;
        }
        serde_json::from_value(payload).expect("server_info decodes")
    }

    #[test]
    fn entry_mutations_wait_for_terminal_reply() {
        for message in [
            crate::fs_entry_duplicate_request("r", "/w", "x"),
            crate::fs_entry_delete_request("r", "/w", "x"),
        ] {
            assert_eq!(response_timeout(&message, Duration::from_secs(5)), None);
        }
    }

    #[test]
    fn host_settings_reply_deadlines_override_connection_timeout() {
        let default = Duration::from_secs(5);
        let install = SessionInboundMessage::PluginSourceInstall(Box::new(
            paseo_protocol::PluginSourceInstallRequestPayload {
                request_id: "r".into(),
                source: paseo_protocol::NonEmptyString::new("example".to_owned()).unwrap(),
                id: None,
                r#ref: None,
                plugin_path: None,
            },
        ));
        let directory = SessionInboundMessage::PluginDirectoryInstall(Box::new(
            paseo_protocol::PluginDirectoryInstallRequestPayload {
                request_id: "r".into(),
                path: paseo_protocol::NonEmptyString::new("/plugin".to_owned()).unwrap(),
                id: None,
            },
        ));
        assert_eq!(
            response_timeout(&directory, default),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            response_timeout(&install, default),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            response_timeout(&crate::project_remove_request("r", "p", false), default),
            None
        );
    }

    #[test]
    fn workspace_and_fork_deadlines_match_upstream() {
        let default = Duration::from_secs(9);
        assert_eq!(
            response_timeout(&crate::archive_workspace_request("r", "w", false), default),
            None
        );
        assert_eq!(
            response_timeout(
                &crate::agent_fork_context_request("r", "a", None, None),
                default
            ),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            response_timeout(&crate::workspace_archive_undo_request("r", "w"), default),
            Some(default)
        );
    }

    #[test]
    fn modern_daemons_assign_subscription_ids() {
        let modern = server_info_with_features(serde_json::json!({ "ownedSubscriptions": true }));
        assert!(server_owns_subscriptions(&modern));
        let request = subscribe_request_for(&modern);
        assert_eq!(request.subscription_id, None);
        assert_eq!(
            serde_json::to_value(&request).expect("subscribe serializes"),
            serde_json::json!({}),
            "a modern subscribe request must not carry a client-chosen id"
        );
    }

    #[test]
    fn legacy_daemons_receive_a_local_listener_id() {
        for legacy in [
            server_info_with_features(serde_json::Value::Null),
            server_info_with_features(serde_json::json!({})),
            server_info_with_features(serde_json::json!({ "ownedSubscriptions": false })),
        ] {
            assert!(!server_owns_subscriptions(&legacy));
            let id = subscribe_request_for(&legacy)
                .subscription_id
                .expect("legacy subscribe carries an id");
            assert!(id.starts_with(LEGACY_SUBSCRIPTION_PREFIX), "{id}");
        }
    }

    static SERVER_INFO_FRAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        std::fs::read_to_string(
            crate::test_paths::manifest_dir()
                .join("../../tests/fixtures/protocol/server_info_session.json"),
        )
        .expect("read server_info_session.json")
    });
    static ACTIVITY_LOG_FRAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        std::fs::read_to_string(
            crate::test_paths::manifest_dir()
                .join("../../tests/fixtures/protocol/activity_log.json"),
        )
        .expect("read activity_log.json")
    });
    const REQUEST_ID: &str = "req-1";
    /// Long enough that a skipped frame surfaces as `ClientError::Timeout`
    /// rather than the protocol error these tests expect.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// One-connection fake daemon on an ephemeral loopback port: it answers the
    /// hello with `server_info`, waits for one client frame, sends `frames`,
    /// then keeps the connection open until the client closes it.
    async fn fake_daemon(frames: Vec<String>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon");
        let listen = listener
            .local_addr()
            .expect("fake daemon address")
            .to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("websocket handshake");
            let hello = socket.next().await;
            assert!(matches!(hello, Some(Ok(Message::Text(_)))), "hello frame");
            socket
                .send(Message::text(SERVER_INFO_FRAME.trim()))
                .await
                .expect("send server_info");
            let request = socket.next().await;
            assert!(
                matches!(request, Some(Ok(Message::Text(_)))),
                "request frame"
            );
            for frame in frames {
                socket.send(Message::text(frame)).await.expect("send frame");
            }
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
        (listen, server)
    }

    async fn connect_fake(listen: &str, home: &Path) -> DaemonClient {
        let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        DaemonClient::connect(listen, home, TEST_TIMEOUT, &identity)
            .await
            .expect("connect to fake daemon")
    }

    fn ping() -> SessionInboundMessage {
        SessionInboundMessage::Ping {
            request_id: REQUEST_ID.to_owned(),
            client_sent_at: None,
        }
    }

    fn pong(request_id: &str) -> String {
        serde_json::json!({
            "type": "session",
            "message": {
                "type": "pong",
                "payload": {
                    "requestId": request_id,
                    "serverReceivedAt": 1,
                    "serverSentAt": 2,
                },
            },
        })
        .to_string()
    }

    async fn request_with_frames(
        frames: Vec<String>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let result = client.request(ping(), REQUEST_ID).await;
        client.close().await;
        server.await.expect("fake daemon task");
        result
    }

    async fn assert_protocol_error(frame: &str, expected: &str) {
        match request_with_frames(vec![frame.to_owned()]).await {
            Err(ClientError::Protocol { message }) => {
                assert!(
                    message.contains(expected),
                    "protocol error {message:?} should mention {expected:?}"
                );
            }
            other => panic!("expected a protocol error for {frame:?}, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn frames_that_name_no_request_leave_the_pending_request_waiting() {
        for frame in [
            "{not json",
            "[1,2,3]",
            r#"{"message":{"type":"pong"}}"#,
            r#"{"type":"session","message":{"payload":{"requestId":"req-1"}}}"#,
            r#"{"type":"session","message":{"type":"fetch_agents_response","payload":{"entries":[]}}}"#,
            r#"{"type":"session","message":{"type":"rpc_error","payload":{"requestId":7,"error":"x"}}}"#,
        ] {
            let result = request_with_frames(vec![frame.to_owned(), pong(REQUEST_ID)]).await;
            assert!(
                matches!(result, Ok(SessionOutboundMessage::Pong { .. })),
                "{frame}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_correlated_response_fails_with_response_validation_error() {
        assert_protocol_error(
            r#"{"type":"session","message":{"type":"pong","payload":{"requestId":"req-1"}}}"#,
            "Response validation failed for pong",
        )
        .await;
    }

    async fn next_event(client: &mut DaemonClient) -> SessionOutboundMessage {
        timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("event arrives")
            .expect("event decodes")
    }

    #[tokio::test]
    async fn tagged_permission_resolution_is_queued_before_the_matching_reply() {
        let resolution = serde_json::json!({ "behavior": "allow" });
        let reply = serde_json::json!({
            "type": "agent_permission_resolved",
            "payload": { "agentId": "a", "requestId": REQUEST_ID, "resolution": resolution }
        });
        let mut event = reply.clone();
        event["payload"]["subscriptionId"] = "sub-events".into();
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = fake_daemon(vec![session_frame(event), session_frame(reply)]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let request = SessionInboundMessage::AgentPermissionResponse {
            agent_id: "a".into(),
            request_id: REQUEST_ID.into(),
            response: serde_json::from_value(resolution).unwrap(),
        };
        let response = client.request(request, REQUEST_ID).await.unwrap();
        assert!(
            matches!(response, SessionOutboundMessage::AgentPermissionResolved { payload }
            if payload.subscription_id.is_none())
        );
        let queued = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(queued, SessionOutboundMessage::AgentPermissionResolved { payload }
            if payload.subscription_id.as_deref() == Some("sub-events"))
        );
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn events_are_retained_and_other_responses_skipped_while_waiting() {
        let frames = vec![
            ACTIVITY_LOG_FRAME.trim().to_owned(),
            r#"{"type":"session","message":{"type":"future.event","payload":{}}}"#.to_owned(),
            r#"{"type":"session","message":{"type":"status","payload":{"status":"error","message":"bad frame"}}}"#.to_owned(),
            r#"{"type":"future.envelope"}"#.to_owned(),
            r#"{"type":"session","message":{"type":"pong","payload":{"requestId":"req-other"}}}"#.to_owned(),
            pong("req-other"),
            pong(REQUEST_ID),
        ];
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let response = client
            .request(ping(), REQUEST_ID)
            .await
            .expect("matching response");
        let SessionOutboundMessage::Pong { payload } = response else {
            panic!("expected pong, got {response:?}");
        };
        assert_eq!(payload.request_id, REQUEST_ID);
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::ActivityLog { .. }
        ));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::OtherStatus { .. }
        ));
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn events_remain_fifo_across_requests_even_after_rpc_error() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (_, id) = request_message(request);
            if id == REQUEST_ID {
                vec![
                    ACTIVITY_LOG_FRAME.trim().to_owned(),
                    pong("other"),
                    pong(id),
                ]
            } else {
                vec![
                    session_frame(serde_json::json!({
                        "type": "status", "payload": {"status": "error", "message": "notice"}
                    })),
                    session_frame(serde_json::json!({
                        "type": "rpc_error",
                        "payload": {"requestId": id, "requestType": "ping",
                                    "error": "rejected", "code": "handler_error"}
                    })),
                    ACTIVITY_LOG_FRAME.trim().to_owned(),
                ]
            }
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        client
            .request(ping(), REQUEST_ID)
            .await
            .expect("first pong");
        let second = SessionInboundMessage::Ping {
            request_id: "second".to_owned(),
            client_sent_at: None,
        };
        assert!(matches!(
            client.request(second, "second").await,
            Err(ClientError::Rpc { request_id, .. }) if request_id == "second"
        ));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::ActivityLog { .. }
        ));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::OtherStatus { .. }
        ));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::ActivityLog { .. }
        ));
        client.close().await;
        server.await.expect("fake daemon task");
    }

    /// Upstream truncates long tool output by UTF-16 units and keeps an unmatched
    /// surrogate half (`retainTextPrefix` in `agent-timeline-content.ts`), which
    /// `JSON.stringify` sends as a lone `\ud83d` escape.
    #[tokio::test]
    async fn frames_with_lone_surrogate_escapes_still_decode() {
        let event = r#"{"type":"session","message":{"type":"activity_log","payload":{"id":"log-1","timestamp":"2026-12-07T10:41:57.123Z","type":"error","content":"cut \udc00"}}}"#;
        let response = r#"{"type":"session","message":{"type":"fetch_agent_timeline_response","payload":{"requestId":"req-1","agentId":"agent-1","agent":null,"direction":"tail","projection":"projected","epoch":"epoch-1","reset":false,"staleCursor":false,"gap":false,"window":{"minSeq":1,"maxSeq":2,"nextSeq":3},"startCursor":null,"endCursor":null,"hasOlder":false,"hasNewer":false,"entries":[{"provider":"claude","item":{"type":"assistant_message","text":"tool output \ud83d"},"timestamp":"2026-11-22T00:00:00.000Z","seqStart":1,"seqEnd":1,"sourceSeqRanges":[{"startSeq":1,"endSeq":1}],"collapsed":[]},{"provider":"claude","item":{"type":"assistant_message","text":"😀 \\ud83d"},"timestamp":"2026-11-22T00:00:01.000Z","seqStart":2,"seqEnd":2,"sourceSeqRanges":[{"startSeq":2,"endSeq":2}],"collapsed":[]}],"error":null}}}"#;
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(vec![event.to_owned(), response.to_owned()]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let result = client.request(ping(), REQUEST_ID).await;
        client.close().await;
        server.await.expect("fake daemon task");
        let message = result.expect("the timeline page decodes");
        let SessionOutboundMessage::FetchAgentTimelineResponse { payload } = message else {
            panic!("expected fetch_agent_timeline_response, got {message:?}");
        };
        let texts = payload
            .entries
            .iter()
            .map(|entry| match &entry.item {
                paseo_protocol::AgentTimelineItem::AssistantMessage { text, .. } => text.as_str(),
                other => panic!("expected an assistant message, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(texts, ["tool output \u{fffd}", "😀 \\ud83d"]);

        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(vec![event.to_owned()]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let message = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("activity_log arrives")
            .expect("activity_log decodes");
        client.close().await;
        server.await.expect("fake daemon task");
        let SessionOutboundMessage::ActivityLog { payload } = message else {
            panic!("expected activity_log, got {message:?}");
        };
        assert_eq!(payload.content, "cut \u{fffd}");
    }

    #[tokio::test]
    async fn rejected_requests_leave_the_event_stream_readable() {
        let home = tempfile::tempdir().expect("client home");
        let rejection = serde_json::json!({
            "type": "session",
            "message": {
                "type": "rpc_error",
                "payload": {
                    "requestId": "fetch-1",
                    "requestType": "fetch_workspaces_request",
                    "error": "Request failed: Subscription IDs are assigned by the host",
                    "code": "handler_error",
                },
            },
        })
        .to_string();
        let (listen, server) =
            fake_daemon(vec![rejection, ACTIVITY_LOG_FRAME.trim().to_owned()]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let rejected = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("rpc_error arrives");
        match rejected {
            Err(ClientError::Rpc {
                request_id,
                request_type,
                code,
                message,
            }) => {
                assert_eq!(request_id, "fetch-1");
                assert_eq!(request_type.as_deref(), Some("fetch_workspaces_request"));
                assert_eq!(code.as_deref(), Some("handler_error"));
                assert_eq!(
                    message,
                    "Request failed: Subscription IDs are assigned by the host"
                );
            }
            other => panic!("expected an rpc rejection, got {other:?}"),
        }
        let next = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("the stream continues after a rejection")
            .expect("activity_log decodes");
        assert!(
            matches!(next, SessionOutboundMessage::ActivityLog { .. }),
            "expected activity_log after the rejection, got {next:?}"
        );
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn next_session_message_decodes_activity_log() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(vec![ACTIVITY_LOG_FRAME.trim().to_owned()]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let message = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("activity_log arrives")
            .expect("activity_log decodes");
        let SessionOutboundMessage::ActivityLog { payload } = message else {
            panic!("expected activity_log, got {message:?}");
        };
        assert_eq!(payload.kind, paseo_protocol::ActivityLogEntryType::Error);
        assert_eq!(
            payload.content,
            "Failed to send agent message: Agent agt_1 not found"
        );
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[test]
    fn hello_advertises_only_supported_binary_capabilities() {
        let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        let capabilities = hello_json(&identity)["capabilities"].clone();
        assert_eq!(capabilities["binary_chunking_v1"], true);
        for absent in ["frame_codecs", "timeline_rewind_operations"] {
            assert!(
                capabilities.get(absent).is_none(),
                "{absent} must not be advertised: {capabilities}"
            );
        }
        for present in [
            "plugin_binary_payloads",
            "terminal_chunked_replay",
            "provider_subagents",
            "projected_subagent_timeline",
            "owned_subscriptions",
            "selective_agent_timeline",
            "explicit_event_subscriptions",
            "timeline_replacement_invalidation",
        ] {
            assert_eq!(capabilities[present], true, "{present}: {capabilities}");
        }
    }

    #[test]
    fn file_transfer_deadline_does_not_overflow() {
        assert_eq!(deadline_after(Duration::MAX), None);
        assert!(deadline_after(Duration::from_secs(1)).is_some());
    }

    #[test]
    fn owned_connections_require_a_host_assigned_subscription_id() {
        match accept_subscription_id_for(true, None) {
            Err(ClientError::Protocol { message }) => assert_eq!(message, OMITTED_SUBSCRIPTION_ID),
            other => panic!("expected the omitted-id protocol error, got {other:?}"),
        }
        assert!(matches!(
            accept_subscription_id_for(true, Some("")),
            Err(ClientError::Protocol { .. })
        ));
        assert_eq!(
            accept_subscription_id_for(true, Some("sub-1")).expect("id accepted"),
            Some("sub-1".to_owned())
        );
        assert_eq!(
            accept_subscription_id_for(false, None).expect("legacy hosts strip the id"),
            None
        );
    }

    const OWNED_SERVER_INFO_FRAME: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"ownedSubscriptions":true}}}}"#;

    /// One-connection fake daemon that answers the hello with `server_info`
    /// and every later client frame with the frames `respond` returns for it.
    async fn scripted_daemon(
        server_info: &'static str,
        respond: impl Fn(&Value) -> Vec<String> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        scripted_frames(server_info, move |request| {
            respond(request).into_iter().map(Message::text).collect()
        })
        .await
    }

    async fn scripted_frames(
        server_info: &'static str,
        respond: impl Fn(&Value) -> Vec<Message> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon");
        let listen = listener
            .local_addr()
            .expect("fake daemon address")
            .to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("websocket handshake");
            let hello = socket.next().await;
            assert!(matches!(hello, Some(Ok(Message::Text(_)))), "hello frame");
            socket
                .send(Message::text(server_info))
                .await
                .expect("send server_info");
            let mut received = Vec::new();
            while let Some(Ok(message)) = socket.next().await {
                match message {
                    Message::Text(text) => {
                        let request: Value =
                            serde_json::from_str(text.as_str()).expect("client frame is JSON");
                        for frame in respond(&request) {
                            socket.send(frame).await.expect("send frame");
                        }
                        received.push(request);
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            received
        });
        (listen, server)
    }

    #[tokio::test]
    async fn routed_handshake_filters_carrier_frames_pins_the_destination_and_closes() {
        use serde_json::json;
        const MANAGER: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"manager","features":{"connectedHosts":true}}}}"#;
        let home = tempfile::tempdir().unwrap();
        let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        for target in ["srv_1", "wrong"] {
            let (listen, server) = scripted_daemon(MANAGER, |request| {
                let (kind, id) = request_message(request);
                match kind {
                    "hosts.route.open.request" => {
                        Uuid::parse_str(request["message"]["scopeId"].as_str().unwrap()).unwrap();
                        vec![
                            ACTIVITY_LOG_FRAME.to_string(),
                            session_frame(json!({"type":"hosts.route.open.response","payload":{"requestId":id,"routeId":"chosen"}})),
                        ]
                    }
                    "hosts.route.frame.request" => {
                        let hello: Value = serde_json::from_str(request["message"]["data"].as_str().unwrap()).unwrap();
                        assert_eq!(hello["type"], "hello");
                        assert!(hello.get("auth").is_none());
                        vec![
                            MANAGER.into(),
                            session_frame(json!({"type":"hosts.route.closed","payload":{"subscriptionId":"other","code":"host_offline","message":"offline"}})),
                            session_frame(json!({"type":"hosts.route.frame","payload":{"subscriptionId":"chosen","data":OWNED_SERVER_INFO_FRAME,"binary":false}})),
                            session_frame(json!({"type":"hosts.route.frame","payload":{"subscriptionId":"chosen","data":r#"{"type":"pong"}"#,"binary":false}})),
                        ]
                    }
                    "hosts.route.close.request" => vec![],
                    _ => panic!("unexpected carrier request {kind}"),
                }
            }).await;
            let result =
                DaemonClient::connect_routed(&listen, home.path(), TEST_TIMEOUT, &identity, target)
                    .await;
            if target == "srv_1" {
                let mut client = result.unwrap();
                assert!(matches!(
                    timeout(TEST_TIMEOUT, client.next_frame())
                        .await
                        .unwrap()
                        .unwrap(),
                    Some(WSOutboundMessage::Pong)
                ));
                drop(client);
            } else {
                assert!(
                    matches!(result, Err(ClientError::Protocol { message }) if message.contains("wrong"))
                );
            }
            let requests = timeout(TEST_TIMEOUT, server).await.unwrap().unwrap();
            assert_eq!(
                requests.last().unwrap()["message"],
                json!({"type":"hosts.route.close.request","routeId":"chosen"})
            );
        }
    }

    #[test]
    fn plugin_queue_reclaims_byte_budget_and_closes_once_on_overflow() {
        let mut queue = PluginQueue::default();
        let event = || PluginRpcEvent::Json(Value::Null);
        assert!(!queue.push(1, PLUGIN_QUEUE_BYTES, event()));
        assert_eq!(queue.pop(), Some(event()));
        assert!(!queue.push(2, PLUGIN_QUEUE_BYTES, event()));
        assert!(queue.push(3, 1, event()));
        assert!(!queue.push(4, 1, event()));
        assert!(matches!(queue.pop(), Some(PluginRpcEvent::Closed(Some(_)))));
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.bytes, 0);
    }

    #[tokio::test]
    async fn slow_plugin_receiver_overflows_without_blocking_other_streams() {
        use paseo_protocol::binary_frames::encode_plugin_event_frame;
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_frames(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            match kind {
                "plugin.rpc.subscribe.request" => {
                    let sub = request["message"]["method"].as_str().unwrap();
                    let mut frames = vec![Message::text(session_frame(json!({
                        "type":"plugin.rpc.subscribe.response","payload":{"requestId":id,"subscriptionId":sub}
                    })))];
                    if sub == "fast" {
                        let event = Message::binary(encode_plugin_event_frame("slow", &[1]).unwrap());
                        frames.extend(std::iter::repeat_n(event, PLUGIN_QUEUE_EVENTS + 1));
                        for value in [1, 2] {
                            frames.push(Message::text(session_frame(json!({
                                "type":"plugin.rpc.event","payload":{"subscriptionId":"fast","event":value}
                            }))));
                        }
                    }
                    frames
                }
                "subscription.release.request" => vec![Message::text(session_frame(json!({
                    "type":"subscription.release.response","payload":{"requestId":id,"subscriptionId":"slow"}
                })))],
                _ => panic!("unexpected {kind}"),
            }
        }).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let (_, mut slow) = client
            .subscribe_plugin_rpc("uploads", "slow", None)
            .await
            .unwrap();
        let (_, mut fast) = client
            .subscribe_plugin_rpc("uploads", "fast", None)
            .await
            .unwrap();
        assert_eq!(
            timeout(TEST_TIMEOUT, fast.recv(&mut client))
                .await
                .unwrap()
                .unwrap(),
            Some(PluginRpcEvent::Json(json!(1)))
        );
        let (id, event) = client.recv_plugin_rpc_event().await.unwrap().unwrap();
        assert_eq!(id, "slow");
        assert!(matches!(event, PluginRpcEvent::Closed(Some(_))));
        assert_eq!(slow.recv(&mut client).await.unwrap(), None);
        assert_eq!(
            client.recv_plugin_rpc_event().await.unwrap(),
            Some(("fast".into(), PluginRpcEvent::Json(json!(2))))
        );
        assert!(
            timeout(TEST_TIMEOUT, client.next_frame())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(!client.plugin_subscriptions.contains_key("slow"));
        client.close().await;
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2]["message"]["subscriptionId"], "slow");
    }

    #[tokio::test]
    async fn plugin_binary_reply_and_subscription_keep_session_events() {
        use paseo_protocol::binary_frames::{
            encode_plugin_event_frame, encode_plugin_output_frame,
        };
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen,server) = scripted_frames(OWNED_SERVER_INFO_FRAME,|request| {
            let (kind,id) = request_message(request);
            match kind {
                "plugin.rpc.subscribe.request" => {
                    assert!(request["message"].get("input").is_none());
                    vec![Message::text(session_frame(json!({
                        "type":"plugin.rpc.subscribe.response","payload":{"requestId":id,"subscriptionId":"sub-1"}
                    })))]
                }
                "plugin.rpc.invoke.request" => vec![
                    Message::text(ACTIVITY_LOG_FRAME.trim()),
                    Message::binary(vec![0x21,9]),
                    Message::binary(encode_plugin_output_frame("other",&[0]).unwrap()),
                    Message::binary(encode_plugin_event_frame("other",&[8]).unwrap()),
                    Message::binary(encode_plugin_event_frame("sub-1",&[9,8,7]).unwrap()),
                    Message::text(session_frame(json!({"type":"plugin.rpc.event","payload":{"subscriptionId":"sub-1","event":42}}))),
                    Message::binary(encode_plugin_output_frame(id,&[0,255,1]).unwrap()),
                    Message::binary(encode_plugin_event_frame("sub-1",&[]).unwrap()),
                    Message::text(session_frame(json!({"type":"plugin.rpc.closed","payload":{"subscriptionId":"sub-1","error":"done"}}))),
                ],
                "subscription.release.request" => vec![Message::text(session_frame(json!({
                    "type":"subscription.release.response","payload":{"requestId":id,"subscriptionId":"sub-1"}
                })))],
                _ => panic!("unexpected {kind}"),
            }
        }).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let (id, mut events) = client
            .subscribe_plugin_rpc("uploads", "watch", None)
            .await
            .unwrap();
        assert_eq!(id, "sub-1");
        assert_eq!(
            client
                .invoke_plugin_rpc_output("uploads", "get", None)
                .await
                .unwrap(),
            PluginRpcOutput::Binary(vec![0, 255, 1])
        );
        for expected in [
            Some(PluginRpcEvent::Binary(vec![9, 8, 7])),
            Some(PluginRpcEvent::Json(json!(42))),
            Some(PluginRpcEvent::Binary(vec![])),
            Some(PluginRpcEvent::Closed(Some("done".into()))),
            None,
        ] {
            assert_eq!(
                timeout(TEST_TIMEOUT, events.recv(&mut client))
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
        }
        assert!(matches!(
            timeout(TEST_TIMEOUT, client.next_session_message())
                .await
                .unwrap()
                .unwrap(),
            SessionOutboundMessage::ActivityLog { .. }
        ));
        client.release_subscription(&id).await.unwrap();
        client.close().await;
        assert_eq!(server.await.unwrap()[2]["message"]["subscriptionId"], id);
    }

    #[tokio::test]
    async fn plugin_json_preserves_null_and_omitted_output() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (_, id) = request_message(request);
            let mut payload = json!({"requestId":id});
            if let Some(input) = request["message"].get("input") {
                payload["output"] = input.clone();
            }
            vec![session_frame(
                json!({"type":"plugin.rpc.invoke.response","payload":payload}),
            )]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        for input in [Some(json!({"ok":true})), Some(Value::Null), None] {
            assert_eq!(
                client
                    .invoke_plugin_rpc_output("uploads", "echo", input.clone())
                    .await
                    .unwrap(),
                PluginRpcOutput::Json(input)
            );
        }
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn terminal_frames_queue_after_subscribe_and_route_by_slot() {
        use paseo_protocol::TerminalClientMessage;
        use paseo_protocol::binary_frames::{TerminalStreamOpcode, encode_terminal_stream_frame};
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_frames(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            let frame = |opcode, slot, payload: &[u8]| {
                Message::binary(encode_terminal_stream_frame(opcode, slot, payload))
            };
            match kind {
                "subscribe_terminal_request" => {
                    assert_eq!(request["message"]["terminalId"], "term-1");
                    vec![
                        Message::text(session_frame(json!({
                            "type":"subscribe_terminal_response",
                            "payload":{"terminalId":"term-1","slot":2,"subscriptionId":"sub-t","error":null,"requestId":id}
                        }))),
                        frame(TerminalStreamOpcode::Restore, 2, b"$ "),
                        frame(TerminalStreamOpcode::Output, 7, b"other"),
                    ]
                }
                "terminal_input" => {
                    assert_eq!(
                        request["message"]["message"],
                        json!({"type":"resize","rows":24,"cols":80,"intent":"claim"})
                    );
                    vec![frame(TerminalStreamOpcode::Output, 2, b"ls")]
                }
                "subscription.release.request" => vec![Message::text(session_frame(json!({
                    "type":"subscription.release.response","payload":{"requestId":id,"subscriptionId":"sub-t"}
                })))],
                _ => panic!("unexpected {kind}"),
            }
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.take_terminal_frames().is_empty());
        let paseo_protocol::SubscribeTerminalResponsePayload::Success(success) =
            client.subscribe_terminal("term-1", None).await.unwrap()
        else {
            panic!("expected a slot")
        };
        assert_eq!(success.slot, 2);
        let mut router = TerminalStreamRouter::default();
        router.attach(success.slot, "term-1");
        client
            .send_terminal_input(
                "term-1",
                TerminalClientMessage::Resize {
                    rows: 24,
                    cols: 80,
                    intent: Some(paseo_protocol::TerminalSizeIntent::Claim),
                },
            )
            .await
            .unwrap();
        let mut events = Vec::new();
        while events.len() < 4 {
            let _ = tokio::time::timeout(TEST_TIMEOUT, client.next_frame())
                .await
                .expect("terminal output");
            for chunk in client.take_terminal_frames() {
                events.extend(router.route(chunk));
            }
        }
        assert_eq!(
            events,
            [
                ("term-1".to_owned(), TerminalStreamEvent::ReplayBegin(None)),
                (
                    "term-1".to_owned(),
                    TerminalStreamEvent::ReplayData(b"$ ".to_vec())
                ),
                ("term-1".to_owned(), TerminalStreamEvent::ReplayEnd),
                (
                    "term-1".to_owned(),
                    TerminalStreamEvent::Output(b"ls".to_vec())
                ),
            ]
        );
        client
            .unsubscribe_terminal("term-1", success.subscription_id.as_deref())
            .await
            .unwrap();
        client.close().await;
        server.await.unwrap();
    }

    fn request_message(request: &Value) -> (&str, &str) {
        let message = &request["message"];
        (
            message["type"].as_str().unwrap_or_default(),
            message["requestId"].as_str().unwrap_or_default(),
        )
    }

    fn session_frame(message: Value) -> String {
        serde_json::json!({ "type": "session", "message": message }).to_string()
    }

    #[test]
    fn enhanced_session_hello_and_timeouts() {
        let mut identity = ClientIdentity::new(ClientType::Browser, "desktop", "1", "desktop-id");
        assert!(
            hello_json(&identity)["capabilities"]
                .get("timeline_rewind_operations")
                .is_none()
        );
        identity.timeline_rewind_operations = true;
        assert_eq!(
            hello_json(&identity)["capabilities"]["timeline_rewind_operations"],
            true
        );
        assert_eq!(
            response_timeout(
                &crate::fetch_recent_provider_sessions_request("r", Default::default()),
                TEST_TIMEOUT
            ),
            Some(Duration::from_secs(100))
        );
        assert_eq!(
            response_timeout(&crate::push_unregister_request("r", "t"), TEST_TIMEOUT),
            Some(Duration::from_secs(2))
        );
    }

    #[tokio::test]
    async fn enhanced_session_requests_correlate_and_preserve_events_and_errors() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let mut snapshot: Value = serde_json::from_str(
            &fs::read_to_string(
                crate::test_paths::manifest_dir()
                    .join("../../tests/fixtures/protocol/agent_snapshot.json"),
            )
            .unwrap(),
        )
        .unwrap();
        snapshot["features"] = json!([{"type":"future"}]);
        snapshot["sessionMetrics"] = json!([{"label":"Cost","value":"1","tone":"future"}]);
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, move |request| {
            let (kind, id) = request_message(request);
            let msg = &request["message"];
            if matches!(kind, "client_heartbeat" | "register_push_token") {
                assert!(msg.get("requestId").is_none());
                return vec![];
            }
            assert!(!id.is_empty());
            let reply = match kind {
                "agent.rewind.request" => {
                    assert_eq!(msg["messageId"], "m");
                    let ok = msg["mode"] == "conversation";
                    return vec![
                        session_frame(json!({"type":"agent.timeline.rewind","payload":{
                            "subscriptionId":"sub","agentId":"a","epoch":"e","seq":12,"retireFromSeq":7
                        }})),
                        session_frame(json!({"type":"agent.rewind.response","payload":{
                            "requestId":"other","agentId":"a","ok":false,"error":"unrelated"
                        }})),
                        session_frame(json!({"type":"agent.rewind.response","payload":{
                            "requestId":id,"agentId":"a","ok":ok,"error":(!ok).then_some("no checkpoint")
                        }})),
                    ];
                }
                "fetch_recent_provider_sessions_request" => {
                    assert_eq!(msg["query"], "q");
                    json!({"type":"fetch_recent_provider_sessions_response",
                           "payload":{"requestId":id,"entries":[]}})
                }
                "import_agent_request" if msg["providerHandleId"] == "s" => {
                    json!({"type":"status","payload":{
                        "requestId":id,"status":"agent_resumed","agentId":"agt_1","agent":snapshot
                    }})
                }
                "import_agent_request" => json!({"type":"status","payload":{
                    "requestId":id,"status":"agent_create_failed","error":"already imported"
                }}),
                "clear_agent_attention" => json!({"type":"clear_agent_attention_response",
                    "payload":{"requestId":id,"agentId":msg["agentId"],"agents":[]}}),
                "push.unregister.request" => {
                    assert_eq!(msg["token"], "t");
                    json!({"type":"push.unregister.response","payload":{"requestId":id}})
                }
                _ => panic!("unexpected request {request}"),
            };
            vec![session_frame(reply)]
        }).await;
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let captured = warnings.clone();
        let mut client = connect_fake(&listen, home.path()).await;
        client.warning_sink = Some(Arc::new(move |line| {
            captured.lock().unwrap().push(line.to_owned());
        }));
        client.register_push_token("t", None).await.unwrap();
        client
            .send_client_heartbeat(ClientHeartbeatPayload {
                device_type: paseo_protocol::ClientDeviceType::Web,
                focused_agent_id: None.into(),
                focused_terminal_id: paseo_protocol::OptionalNullable::Null,
                last_activity_at: "now".into(),
                app_visible: true,
                app_visibility_changed_at: None,
            })
            .await
            .unwrap();
        client.unregister_push_token("t").await.unwrap();
        let ids = AgentIds::Many(vec!["a".into()]);
        assert_eq!(
            client
                .clear_agent_attention(ids.clone())
                .await
                .unwrap()
                .agent_id,
            ids
        );
        assert!(
            client
                .rewind_agent("a", "m", AgentRewindMode::Conversation)
                .await
                .unwrap()
                .ok
        );
        assert!(matches!(
            client.next_session_message().await.unwrap(),
            SessionOutboundMessage::AgentTimelineRewind { .. }
        ));
        assert!(
            matches!(client.rewind_agent("a","m",AgentRewindMode::Files).await,Err(ClientError::Protocol{message}) if message=="no checkpoint")
        );
        assert!(
            client
                .fetch_recent_provider_sessions(FetchRecentProviderSessionsOptions {
                    query: Some("q".into()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .entries
                .is_empty()
        );
        let options = ImportAgentOptions {
            provider_handle_id: Some("s".into()),
            ..Default::default()
        };
        let imported = client.import_agent(options).await.unwrap();
        assert_eq!(imported.id, "agt_1");
        assert!(imported.features.unwrap().is_empty());
        assert!(imported.session_metrics.unwrap().is_empty());
        assert_eq!(
            warnings.lock().unwrap().as_slice(),
            [
                "paseo: Skipped message elements this client does not recognize (msgType=status, skipped=message.payload.agent.features.0,message.payload.agent.sessionMetrics.0)"
            ]
        );
        assert!(
            matches!(client.import_agent(Default::default()).await,Err(ClientError::Protocol{message}) if message=="already imported")
        );
        client.close().await;
        assert_eq!(server.await.unwrap().len(), 9);
    }

    #[tokio::test]
    async fn read_file_bytes_routes_stream_and_keeps_events() {
        let (mut client, mut socket) = framed_pair(false).await;
        client.request_timeout = Duration::from_millis(500);
        let serve = async {
            let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let (_, id) = request_message(&request);
            assert_eq!(request["message"]["acceptBinary"], true);
            assert_eq!(request["message"]["maxBytes"], 3);
            let metadata = FileBeginMetadata {
                mime: "application/octet-stream".into(),
                size: 3,
                encoding: FileTransferEncoding::Binary,
                modified_at: "now".into(),
                revision: Some("rev".into()),
                file_name: Some("x".into()),
            };
            for frame in [
                Message::binary(encode_file_begin(id, &metadata).unwrap()),
                Message::binary(encode_file_chunk(id, &[0, 255]).unwrap()),
                Message::text(ACTIVITY_LOG_FRAME.trim()),
                Message::binary(encode_file_end("unrelated").unwrap()),
                Message::binary(encode_file_chunk(id, &[7]).unwrap()),
                Message::binary(encode_file_end(id).unwrap()),
            ] {
                socket.send(frame.clone()).await.unwrap();
                if frame.is_binary() {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                }
            }
        };
        let (result, ()) = tokio::join!(client.read_file_bytes("/w", "x", Some(3)), serve);
        let file = result.unwrap();
        assert_eq!(file.bytes, [0, 255, 7]);
        assert_eq!(file.file_name.as_deref(), Some("x"));
        assert_eq!(file.revision.as_deref(), Some("rev"));
        assert!(matches!(
            next_event(&mut client).await,
            SessionOutboundMessage::ActivityLog { .. }
        ));
    }

    #[tokio::test]
    async fn read_file_bytes_inline_and_errors() {
        use serde_json::json;
        let (mut client, mut socket) = framed_pair(false).await;
        for path in ["text", "image", "missing"] {
            let serve = async {
                let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
                let request: Value = serde_json::from_str(&request).unwrap();
                let (_, id) = request_message(&request);
                let file = match path {
                    "text" => {
                        json!({"path":path,"kind":"text","encoding":"utf-8","content":"雪","size":3,"modifiedAt":"now"})
                    }
                    "image" => {
                        json!({"path":path,"kind":"image","encoding":"base64","content":"AP8=","size":2,"modifiedAt":"now"})
                    }
                    _ => Value::Null,
                };
                socket.send(Message::text(session_frame(json!({
                    "type":"file_explorer_response","payload":{"requestId":id,"cwd":"/w","path":path,
                    "mode":"file","file":file,"directory":null,"error":(path=="missing").then_some("missing")}
                })))).await.unwrap();
            };
            let (result, ()) = tokio::join!(client.read_file_bytes("/w", path, None), serve);
            match path {
                "text" => assert_eq!(result.unwrap().bytes, "雪".as_bytes()),
                "image" => assert_eq!(result.unwrap().bytes, [0, 255]),
                _ => assert!(
                    matches!(result, Err(ClientError::Protocol {message}) if message=="missing")
                ),
            }
        }
    }

    #[test]
    fn read_file_bytes_rejects_invalid_sequences() {
        use paseo_protocol::FileTransferFrame;
        let begin = FileTransferFrame::Begin {
            request_id: "x".into(),
            metadata: FileBeginMetadata {
                mime: "text/plain".into(),
                size: 1,
                encoding: FileTransferEncoding::Utf8,
                modified_at: "now".into(),
                revision: None,
                file_name: None,
            },
        };
        let end = FileTransferFrame::End {
            request_id: "x".into(),
        };
        let chunk = FileTransferFrame::Chunk {
            request_id: "x".into(),
            payload: vec![1, 2],
        };
        let mut active = None;
        for frame in [end.clone(), chunk.clone()] {
            assert!(FileBytes::receive(&mut active, frame, None).is_err());
        }
        assert!(FileBytes::receive(&mut active, begin.clone(), Some(0)).is_err());
        FileBytes::receive(&mut active, begin.clone(), None).unwrap();
        for frame in [begin, chunk, end] {
            assert!(FileBytes::receive(&mut active, frame, None).is_err());
        }
    }

    #[tokio::test]
    async fn list_directory_requests_list_mode() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (_, id) = request_message(request);
            assert_eq!(
                request["message"],
                json!({
                    "type": "file_explorer_request", "requestId": id, "cwd": "/w",
                    "path": "src", "mode": "list"
                })
            );
            vec![session_frame(json!({
                "type": "file_explorer_response", "payload": {"requestId": id,
                "cwd": "/w", "path": "src", "mode": "list",
                "directory": {"path": "src", "entries": []}, "file": null,
                "error": null}
            }))]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert_eq!(
            client
                .list_directory("/w", Some("src"))
                .await
                .unwrap()
                .directory
                .unwrap()
                .path,
            "src"
        );
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fs_entry_create_and_fs_file_write_conflict() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            let response = match kind {
                "fs.entry.create.request" => {
                    assert_eq!(
                        request["message"],
                        json!({
                            "type": kind, "requestId": id, "cwd": "/w", "parentPath": "src",
                            "name": "a", "kind": "file"
                        })
                    );
                    json!({
                        "type": "fs.entry.create.response", "payload": {"requestId": id,
                        "cwd": "/w", "parentPath": "src", "path": "src/a", "success": true,
                        "error": null}
                    })
                }
                "fs.file.write.request" => {
                    assert_eq!(
                        request["message"],
                        json!({
                            "type": kind, "requestId": id, "cwd": "/w", "path": "src/a",
                            "content": "hi", "expectedModifiedAt": "then",
                            "expectedRevision": "old"
                        })
                    );
                    json!({
                        "type": "fs.file.write.response", "payload": {"requestId": id,
                        "result": {"status": "conflict", "version": {"status": "missing",
                        "cwd": "/w", "path": "src/a"}}}
                    })
                }
                _ => panic!("unexpected {kind}"),
            };
            vec![session_frame(response)]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(
            client
                .fs_entry_create(
                    "/w",
                    "src",
                    "a",
                    paseo_protocol::FileExplorerEntryKind::File
                )
                .await
                .unwrap()
                .success
        );
        let write = client
            .fs_file_write("/w", "src/a", "hi".into(), None, "then", Some("old".into()))
            .await
            .unwrap();
        assert!(matches!(
            write.result,
            paseo_protocol::FileWriteResult::Conflict {
                version: paseo_protocol::FileVersion::Missing { .. }
            }
        ));
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fs_file_subscribe_buffers_update_before_reply() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            assert_eq!(kind, "fs.file.subscribe.request");
            assert_eq!(request["message"]["subscriptionId"], "watch");
            let version = json!({"status": "missing", "cwd": "/w", "path": "a"});
            vec![
                session_frame(json!({
                    "type": "fs.file.update", "payload": {"subscriptionId": "watch",
                    "version": version}
                })),
                session_frame(json!({
                    "type": "fs.file.subscribe.response", "payload": {"requestId": id,
                    "subscriptionId": "watch", "initial": version}
                })),
            ]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        let sub = client
            .fs_file_subscribe("/w", "a", Some("watch".into()))
            .await
            .unwrap();
        let event = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .unwrap()
            .unwrap();
        let SessionOutboundMessage::FsFileUpdate { payload } = event else {
            panic!("expected fs.file.update");
        };
        assert_eq!(payload.subscription_id, sub.subscription_id);
        assert_eq!(payload.version, sub.initial);
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn schedule_list_schedule_create_and_schedule_run_once() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            let mut schedule = json!({
                "id": "s", "name": null, "prompt": "check",
                "cadence": {"type": "every", "everyMs": 1000},
                "target": {"type": "agent", "agentId": "a"}, "status": "active",
                "createdAt": "now", "updatedAt": "now", "nextRunAt": null,
                "lastRunAt": null, "pausedAt": null, "expiresAt": null,
                "maxRuns": null
            });
            let payload = match kind {
                "schedule/list" => json!({"requestId": id, "schedules": [], "error": null}),
                "schedule/create" => {
                    assert_eq!(
                        request["message"],
                        json!({
                            "type": kind, "requestId": id, "prompt": "check",
                            "cadence": schedule["cadence"], "target": schedule["target"]
                        })
                    );
                    json!({"requestId": id, "schedule": schedule, "error": null})
                }
                "schedule/run-once" => {
                    assert_eq!(request["message"]["scheduleId"], "s");
                    schedule["runs"] = json!([]);
                    json!({"requestId": id, "schedule": schedule, "error": null})
                }
                _ => panic!("unexpected {kind}"),
            };
            vec![session_frame(
                json!({"type": format!("{kind}/response"), "payload": payload}),
            )]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.schedule_list().await.unwrap().schedules.is_empty());
        let created = client
            .schedule_create(
                "check",
                paseo_protocol::ScheduleCadence::Every { every_ms: 1000 },
                paseo_protocol::ScheduleCreateTarget::Agent {
                    agent_id: "a".into(),
                },
                Default::default(),
            )
            .await
            .unwrap()
            .schedule
            .into_option()
            .unwrap();
        client.request_timeout = Duration::ZERO;
        let result = client
            .schedule_run_once(&created.id, Duration::from_secs(120))
            .await
            .unwrap();
        assert_eq!(result.schedule.into_option().unwrap().id, created.id);
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn schedule_payload_error_and_rpc_error() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            vec![session_frame(match kind {
                "schedule/list" => json!({
                    "type": "schedule/list/response", "payload": {"requestId": id,
                    "schedules": [], "error": "failed"}
                }),
                "schedule/delete" => json!({
                    "type": "rpc_error", "payload": {"requestId": id, "requestType": kind,
                    "error": "missing", "code": "schedule_request_failed"}
                }),
                _ => panic!("unexpected {kind}"),
            })]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(matches!(
            client.schedule_list().await,
            Err(ClientError::Rpc { message, code: None, .. }) if message == "failed"
        ));
        assert!(matches!(
            client.schedule_delete("s").await,
            Err(ClientError::Rpc { message, code: Some(code), .. })
                if message == "missing" && code == "schedule_request_failed"
        ));
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stop_background_work_correlates_by_request_id() {
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            assert_eq!(kind, "agent.background_work.stop.request");
            assert!(!id.is_empty());
            assert_eq!(request["message"]["agentId"], "a");
            assert_eq!(request["message"]["itemId"], "task");
            assert_eq!(request["message"]["stopToken"], "token");
            let reply = |request_id: &str, error: Option<&str>| {
                session_frame(serde_json::json!({
                    "type":"agent.background_work.stop.response",
                    "payload":{"agentId":"a","itemId":"task","requestId":request_id,"error":error}
                }))
            };
            vec![reply("unrelated", Some("expired")), reply(id, None)]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        let response = client
            .stop_background_work("a", "task", "token")
            .await
            .unwrap();
        assert_eq!(response.item_id, "task");
        assert_ne!(response.request_id, "unrelated");
        assert!(response.error.into_option().is_none());
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn agent_tab_actions_correlate_replies() {
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            assert!(!id.is_empty());
            assert_eq!(request["message"]["agentId"], "a");
            let reply = match kind {
                "update_agent_request" => {
                    assert_eq!(request["message"]["name"], "New");
                    serde_json::json!({"type":"update_agent_response","payload":{
                        "agentId":"a","requestId":id,"accepted":true,"error":null
                    }})
                }
                "archive_agent_request" => serde_json::json!({"type":"agent_archived","payload":{
                    "agentId":"a","requestId":id,"archivedAt":"2026-01-01T00:00:00.000Z"
                }}),
                _ => panic!("unexpected request {kind}"),
            };
            vec![pong("unrelated"), session_frame(reply)]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        let ack = client.update_agent("a", "New").await.unwrap();
        assert!(ack.accepted);
        let archived = client.archive_agent("a").await.unwrap();
        assert_eq!(archived.archived_at, "2026-01-01T00:00:00.000Z");
        assert_ne!(ack.request_id, archived.request_id);
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn both_readers_report_validation_failures_and_skipped_elements_once() {
        for pending in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let frames = vec![
                session_frame(serde_json::json!({"type":"future.event","payload":{}})),
                session_frame(
                    serde_json::json!({"type":"daemon.clients.changed","payload":{
                        "subscriptionId":"sub","sessions":[{"transport":"future"},{"transport":"future"}]
                    }}),
                ),
                pong(REQUEST_ID),
            ];
            let (listen, server) = fake_daemon(frames).await;
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let captured = warnings.clone();
            let mut identity =
                ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
            identity.warning_sink = Some(Arc::new(move |line| {
                captured.lock().unwrap().push(line.to_owned());
            }));
            let mut client = DaemonClient::connect(&listen, home.path(), TEST_TIMEOUT, &identity)
                .await
                .unwrap();
            if pending {
                client.request(ping(), REQUEST_ID).await.unwrap();
            } else {
                client.send(ping()).await.unwrap();
            }
            timeout(TEST_TIMEOUT, client.next_session_message())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                warnings.lock().unwrap().as_slice(),
                [
                    "paseo: Message validation failed (msgType=session, error=unknown message variant `future.event`)",
                    "paseo: Skipped message elements this client does not recognize (msgType=daemon.clients.changed, skipped=message.payload.sessions.0,message.payload.sessions.1)",
                ]
            );
            client.close().await;
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn unrecognized_frames_are_skipped_and_the_connection_stays_readable() {
        let home = tempfile::tempdir().expect("client home");
        let frames = vec![
            r#"{"type":"session","message":{"type":"future.event","payload":{"x":1}}}"#.to_owned(),
            r#"{"type":"session","message":{"type":"agent_stream","payload":{"agentId":"a","timestamp":"t","event":{"type":"future_event"}}}}"#.to_owned(),
            "{not json".to_owned(),
            r#"{"type":"future.envelope"}"#.to_owned(),
            ACTIVITY_LOG_FRAME.trim().to_owned(),
        ];
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let message = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("the known event arrives")
            .expect("unknown frames do not fail the stream");
        assert!(
            matches!(message, SessionOutboundMessage::ActivityLog { .. }),
            "expected activity_log after the skipped frames, got {message:?}"
        );
        assert_eq!(client.unrecognized_frames(), 4);
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn non_server_info_statuses_are_delivered_as_other_status() {
        let home = tempfile::tempdir().expect("client home");
        let frames = vec![
            r#"{"type":"session","message":{"type":"status","payload":{"status":"error","message":"Invalid message"}}}"#.to_owned(),
        ];
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let message = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("status arrives")
            .expect("status/error decodes");
        let SessionOutboundMessage::OtherStatus { payload } = message else {
            panic!("expected a non-server_info status, got {message:?}");
        };
        assert_eq!(payload.status, "error");
        assert_eq!(client.unrecognized_frames(), 0);
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn an_undecodable_response_fails_only_its_request() {
        let home = tempfile::tempdir().expect("client home");
        let frames = vec![
            r#"{"type":"session","message":{"type":"fetch_agents_response","payload":{"requestId":"req-1","entries":"not a list"}}}"#.to_owned(),
            ACTIVITY_LOG_FRAME.trim().to_owned(),
        ];
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        match timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("the invalid response arrives")
        {
            Err(ClientError::InvalidResponse {
                request_id,
                response_type,
                message,
            }) => {
                assert_eq!(request_id, REQUEST_ID);
                assert_eq!(response_type, "fetch_agents_response");
                assert_eq!(
                    message,
                    "Response validation failed for fetch_agents_response"
                );
            }
            other => panic!("expected an invalid response error, got {other:?}"),
        }
        let next = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("the stream continues")
            .expect("activity_log decodes");
        assert!(matches!(next, SessionOutboundMessage::ActivityLog { .. }));
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn queue_rpcs_require_the_agent_message_queue_feature() {
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |_| Vec::new()).await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(!client.supports_agent_message_queue());
        assert!(client.agent_queue_sync("a", true, None).await.is_err());
        assert!(client.agent_queue_withdraw("a", "m").await.is_err());
        assert!(
            client
                .agent_queue_promote("a", "m", ActiveTurnBehavior::Steer)
                .await
                .is_err()
        );
        client.close().await;
        assert!(server.await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn queue_sync_resumes_with_a_host_assigned_id_and_buffers_early_updates() {
        const QUEUE_SERVER_INFO: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"ownedSubscriptions":true,"agentMessageQueue":true}}}}"#;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(QUEUE_SERVER_INFO, |request| {
            let (_, id) = request_message(request);
            assert!(!id.is_empty());
            assert_eq!(
                request["message"],
                serde_json::json!({
                    "type": "agent.queue.sync.request", "requestId": id,
                    "args": {"agentId": "a"}, "subscribe": {},
                    "sync": {"epoch": "epoch-1", "afterSeq": 2}
                })
            );
            vec![
                session_frame(serde_json::json!({
                    "type": "agent.queue.update",
                    "payload": {
                        "subscriptionId": "sub-q", "epoch": "epoch-1", "prevSeq": 3, "seq": 4,
                        "event": {"upserts": [], "removals": [{"id": "m", "seq": 4}]}
                    }
                })),
                session_frame(serde_json::json!({
                    "type": "agent.queue.sync.response",
                    "payload": {
                        "requestId": id, "subscriptionId": "sub-q", "error": null,
                        "sync": {"mode": "changes", "epoch": "epoch-1", "headSeq": 3},
                        "delta": {"upserts": [], "removals": [], "meta": {"held": false}}
                    }
                })),
            ]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        let cursor = SyncCursor {
            epoch: "epoch-1".into(),
            after_seq: 2,
        };
        let reply = client
            .agent_queue_sync("a", true, Some(cursor))
            .await
            .unwrap();
        assert_eq!(reply.subscription_id.as_deref(), Some("sub-q"));
        let update = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .unwrap()
            .unwrap();
        let SessionOutboundMessage::AgentQueueUpdate { payload } = update else {
            panic!("expected queued agent.queue.update");
        };
        assert_eq!(payload.subscription_id, reply.subscription_id);
        assert_eq!(payload.prev_seq, reply.sync.unwrap().head_seq);
        assert_eq!(payload.event.removals[0].id, "m");
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn timeline_options_follow_host_features() {
        use serde_json::json;
        const MODERN: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"ownedSubscriptions":true,"timelineFreshnessCheck":true,"wholeTurnTimeline":true}}}}"#;
        for (info, supported) in [(MODERN, true), (OWNED_SERVER_INFO_FRAME, false)] {
            let home = tempfile::tempdir().unwrap();
            let (listen, server) = scripted_daemon(info, move |request| {
                let (kind, id) = request_message(request);
                let response = match kind {
                    "agent.timeline.set_subscription.request" => {
                        let mut payload = json!({
                            "subscriptionId":"sub","agentIds":["a"],"requestId":id
                        });
                        if supported {
                            payload["timelines"] = json!({"a":"behind"});
                            payload["agents"] = json!({});
                        }
                        json!({"type":"agent.timeline.set_subscription.response","payload":payload})
                    }
                    "fetch_agent_timeline_request" => json!({
                        "type":"fetch_agent_timeline_response","payload":{
                            "requestId":id,"agentId":"a","agent":null,"direction":"before",
                            "projection":"projected","epoch":"e","reset":false,"staleCursor":false,
                            "gap":false,"window":{"minSeq":1,"maxSeq":2,"nextSeq":3},
                            "startCursor":null,"endCursor":null,"hasOlder":false,"hasNewer":true,
                            "entries":[],"error":null
                        }
                    }),
                    _ => panic!("unexpected request {kind}"),
                };
                vec![session_frame(response)]
            })
            .await;
            let mut client = connect_fake(&listen, home.path()).await;
            assert!(!client.supports_timeline_prompt_index());
            assert!(client.list_agent_timeline_prompts("a").await.is_err());
            let cursor = AgentTimelineCursor {
                epoch: "e".into(),
                seq: 2,
            };
            let sub = client
                .observe_timeline_with_cursors(
                    vec!["a".into()],
                    Some(BTreeMap::from([("a".into(), cursor.clone())])),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sub.timelines.as_ref().map(|m| m["a"]),
                supported.then_some(paseo_protocol::TimelineFreshness::Behind)
            );
            assert_eq!(sub.agents.is_some(), supported);
            client
                .fetch_agent_timeline(
                    "a",
                    Some(AgentTimelineDirection::Before),
                    Some(cursor.clone()),
                    Some(1),
                    true,
                )
                .await
                .unwrap();
            client
                .fetch_agent_timeline_window("a", cursor.clone(), 40)
                .await
                .unwrap();
            client.close().await;
            let requests = server.await.unwrap();
            let sub = &requests[0]["message"];
            let fetch = &requests[1]["message"];
            assert_eq!(
                sub.get("cursors"),
                supported.then_some(&json!({"a":cursor}))
            );
            assert_eq!(fetch.get("wholeTurns"), supported.then_some(&json!(true)));
            assert_eq!(fetch["cursor"], json!(cursor));
            assert_eq!(fetch["direction"], "before");
            assert!(fetch.get("mergeWindow").is_none());
            let window = &requests[2]["message"];
            assert_eq!(window["mergeWindow"], true);
            assert_eq!(window["cursor"], json!(cursor));
            assert_eq!(window["direction"], "before");
            assert_eq!(window["limit"], 40);
            assert_eq!(window.get("wholeTurns"), supported.then_some(&json!(false)));
        }
    }

    #[tokio::test]
    async fn append_agent_timeline_item_correlates_the_commit() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, id) = request_message(request);
            assert_eq!(kind, "agent.timeline.append.request");
            assert_eq!(request["message"]["agentId"], "a");
            assert_eq!(
                request["message"]["item"],
                json!({"type":"plugin","id":"1","kind":"test","version":1,"data":null})
            );
            vec![session_frame(json!({
                "type":"agent.timeline.append.response",
                "payload":{"requestId":id,"seq":5,"epoch":"e"}
            }))]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        let item = paseo_protocol::AgentTimelineAppendItem::Plugin {
            id: "1".into(),
            kind: "test".into(),
            version: paseo_protocol::PositiveU64(1),
            data: Value::Null,
        };
        let commit = client.append_agent_timeline_item("a", item).await.unwrap();
        assert_eq!(commit.seq, 5);
        assert_eq!(commit.epoch, "e");
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn search_and_prompts_with_prompt_index() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        const INFO: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"ownedSubscriptions":true,"agentTimelinePromptIndex":true}}}}"#;
        let (listen,server) = scripted_daemon(INFO, |request| {
            let (kind,id) = request_message(request);
            assert_eq!(request["message"]["agentId"],"a");
            let response = match kind {
                "agent.timeline.search.request" => {
                    assert_eq!(request["message"]["query"],"term");
                    assert_eq!(request["message"]["cursor"],5);
                    json!({"type":"agent.timeline.search.response","payload":{
                        "agentId":"a","requestId":id,"epoch":"e","locations":[{"seq":6,"role":"user"}],
                        "nextCursor":null,"error":null
                    }})
                }
                "agent.timeline.list_prompts.request" => json!({
                    "type":"agent.timeline.list_prompts.response","payload":{
                        "agentId":"a","requestId":id,"epoch":"e","prompts":[
                            {"seq":6,"timestamp":"2026-12-15T00:00:00Z","preview":"term"}
                        ],"error":null
                    }
                }),
                _ => panic!("unexpected request {kind}"),
            };
            vec![session_frame(response)]
        }).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let search = client
            .search_agent_timeline("a", "term", Some(5))
            .await
            .unwrap();
        assert_eq!(search.locations[0].seq, 6);
        let prompts = client.list_agent_timeline_prompts("a").await.unwrap();
        assert_eq!(prompts.prompts[0].preview, "term");
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn owned_connections_observe_timelines_and_events_and_release_them() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |request| {
            let (kind, request_id) = request_message(request);
            match kind {
                "agent.timeline.set_subscription.request" => {
                    vec![session_frame(serde_json::json!({
                        "type": "agent.timeline.set_subscription.response",
                        "payload": {
                            "subscriptionId": "sub-timeline",
                            "agentIds": request["message"]["agentIds"].clone(),
                            "requestId": request_id,
                        },
                    }))]
                }
                "session.events.set_subscription.request" => {
                    vec![session_frame(serde_json::json!({
                        "type": "session.events.set_subscription.response",
                        "payload": { "requestId": request_id, "subscriptionId": "sub-events" },
                    }))]
                }
                "subscription.release.request" => vec![session_frame(serde_json::json!({
                    "type": "subscription.release.response",
                    "payload": {
                        "requestId": request_id,
                        "subscriptionId": request["message"]["subscriptionId"].clone(),
                    },
                }))],
                _ => Vec::new(),
            }
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.takes_timeline_subscriptions());
        assert!(client.takes_event_subscriptions());

        let timeline = client
            .observe_timeline(vec!["agent-1".to_owned()])
            .await
            .expect("timeline subscription accepted")
            .expect("owned connections take timeline subscriptions");
        assert_eq!(timeline.subscription_id.as_deref(), Some("sub-timeline"));
        let events = client
            .observe_events(
                &[
                    SessionEventSubscription::AgentPermissionRequest,
                    SessionEventSubscription::StatusServerInfo,
                ],
                Some(false),
            )
            .await
            .expect("events subscription accepted")
            .expect("owned connections take event subscriptions");
        assert_eq!(events.subscription_id.as_deref(), Some("sub-events"));
        client
            .release_subscription("sub-timeline")
            .await
            .expect("release is echoed");
        client.close().await;

        let received = server.await.expect("fake daemon task");
        let kinds: Vec<&str> = received
            .iter()
            .map(|request| request_message(request).0)
            .collect();
        assert_eq!(
            kinds,
            [
                "agent.timeline.set_subscription.request",
                "session.events.set_subscription.request",
                "subscription.release.request",
            ]
        );
        assert_eq!(
            received[0]["message"]["agentIds"],
            serde_json::json!(["agent-1"])
        );
        assert!(received[0]["message"].get("cursors").is_none());
        assert_eq!(
            received[1]["message"]["events"],
            serde_json::json!(["agent_permission_request", "status.server_info"])
        );
        assert_eq!(received[1]["message"]["notifications"], false);
        assert_eq!(received[2]["message"]["subscriptionId"], "sub-timeline");
    }

    #[tokio::test]
    async fn an_owned_subscribe_response_without_an_id_is_a_protocol_error() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |request| {
            let (_, request_id) = request_message(request);
            vec![session_frame(serde_json::json!({
                "type": "agent.timeline.set_subscription.response",
                "payload": { "agentIds": [], "requestId": request_id },
            }))]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        match client.observe_timeline(Vec::new()).await {
            Err(ClientError::Protocol { message }) => assert_eq!(message, OMITTED_SUBSCRIPTION_ID),
            other => panic!("expected the omitted-id protocol error, got {other:?}"),
        }
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn legacy_hosts_without_the_features_take_no_subscription_requests() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(&SERVER_INFO_FRAME, |_| Vec::new()).await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(!client.takes_timeline_subscriptions());
        assert!(!client.takes_event_subscriptions());
        assert_eq!(
            client
                .observe_timeline(vec!["agent-1".to_owned()])
                .await
                .expect("nothing to send"),
            None
        );
        assert_eq!(
            client
                .observe_events(&[SessionEventSubscription::AgentPermissionRequest], None)
                .await
                .expect("nothing to send"),
            None
        );
        client.close().await;
        assert!(server.await.expect("fake daemon task").is_empty());
    }

    const EXPLICIT_EVENTS_SERVER_INFO_FRAME: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"explicitEventSubscriptions":true}}}}"#;

    #[tokio::test]
    async fn legacy_hosts_with_explicit_events_receive_only_the_legacy_event_set() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) =
            scripted_daemon(EXPLICIT_EVENTS_SERVER_INFO_FRAME, |_| Vec::new()).await;
        let client = connect_fake(&listen, home.path()).await;
        assert!(!client.owned_subscriptions());
        assert!(client.takes_event_subscriptions());
        assert!(!client.takes_timeline_subscriptions());
        let message = client
            .events_subscription_request(
                "req-events",
                &[
                    SessionEventSubscription::AgentPermissionRequest,
                    SessionEventSubscription::StatusServerInfo,
                ],
                Some(true),
            )
            .expect("the legacy event is still requested");
        let SessionInboundMessage::SessionEventsSetSubscription(payload) = message else {
            panic!("expected an events subscription request");
        };
        assert_eq!(
            payload.events,
            [SessionEventSubscription::AgentPermissionRequest]
        );
        assert_eq!(
            client.events_subscription_request(
                "req-none",
                &[SessionEventSubscription::StatusServerInfo],
                None
            ),
            None,
            "a legacy host is not asked for events it cannot deliver"
        );
        client.close().await;
        server.await.expect("fake daemon task");
    }

    const USAGE_SERVER_INFO_FRAME: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"ownedSubscriptions":true,"usageSources":true,"usageReportUpdates":true}}}}"#;

    fn usage_report(id: &str) -> Value {
        serde_json::json!({
            "id": id, "account": {}, "fetchedAt": "2026-12-12T00:00:00.000Z",
            "sourceId": "claude", "sourceLabel": "Claude",
            "report": {"status": "available", "windows": [
                {"id": "weekly", "label": "Weekly", "shortLabel": "wk", "summary": true, "usedPct": 12}
            ]},
        })
    }

    #[tokio::test]
    async fn usage_report_subscriptions_require_the_usage_report_updates_feature() {
        let home = tempfile::tempdir().expect("client home");
        let events = [
            SessionEventSubscription::ProjectUpdate,
            SessionEventSubscription::CheckoutStatusUpdate,
            SessionEventSubscription::StatusUsageReportChanged,
        ];
        for (server_info, expected) in [
            (OWNED_SERVER_INFO_FRAME, &events[..2]),
            (USAGE_SERVER_INFO_FRAME, &events[..]),
        ] {
            let (listen, server) = scripted_daemon(server_info, |_| Vec::new()).await;
            let client = connect_fake(&listen, home.path()).await;
            let Some(SessionInboundMessage::SessionEventsSetSubscription(payload)) =
                client.events_subscription_request("req-events", &events, None)
            else {
                panic!("expected an events subscription request");
            };
            assert_eq!(payload.events, expected);
            client.close().await;
            server.await.expect("fake daemon task");
        }
    }

    #[tokio::test]
    async fn daemon_controls_and_legacy_usage_correlate_replies_and_queue_progress() {
        use serde_json::json;
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(
            r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"providerUsageList":true,"daemonSelfUpdate":true}}}}"#,
            |request| {
                let (kind, id) = request_message(request);
                assert!(!id.is_empty());
                match kind {
                    "daemon.update.request" => {
                        let progress = |request_id: &str, phase: &str| session_frame(json!({"type":"daemon.update.progress","payload":{"requestId":request_id,"phase":phase}}));
                        vec![
                            progress("other", "starting"),
                            progress(id, "starting"),
                            progress(id, "downloading"),
                            progress(id, "installing"),
                            progress(id, "complete"),
                            session_frame(json!({"type":"daemon.update.response","payload":{
                                "requestId":id,"success":true,"error":null,"previousVersion":"1","newVersion":"2"
                            }})),
                        ]
                    }
                    "provider.usage.list.request" => vec![session_frame(json!({
                        "type":"provider.usage.list.response",
                        "payload":{"requestId":id,"fetchedAt":"2026-01-01T00:00:00Z","providers":[]}
                    }))],
                    "restart_server_request" => {
                        assert_eq!(request["message"], json!({"type":kind,"requestId":id,"reason":"settings"}));
                        ["other", id].into_iter().map(|request_id| session_frame(json!({
                            "type":"status","payload":{"status":"restart_requested","clientId":"cli","requestId":request_id,"reason":"settings"}
                        }))).collect()
                    }
                    _ => panic!("unexpected request {kind}"),
                }
            },
        ).await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.supports_daemon_self_update());
        assert!(client.supports_provider_usage_list());
        assert!(client.supports_usage_reports());
        assert!(!client.supports_usage_sources());
        use paseo_protocol::DaemonUpdatePhase::*;
        let mut phases = Vec::new();
        let streamed = client
            .daemon_update_with_progress(|phase| phases.push(phase))
            .await
            .expect("streamed update");
        assert!(streamed.success);
        assert_eq!(phases, [Starting, Downloading, Installing, Complete]);
        let update = client.daemon_update().await.expect("update");
        assert!(update.success);
        assert!(matches!(
            timeout(TEST_TIMEOUT, client.next_session_message())
                .await
                .expect("queued progress"),
            Ok(SessionOutboundMessage::DaemonUpdateProgress { payload })
                if payload.request_id == update.request_id
                    && payload.phase == Starting
        ));
        let usage = client.provider_usage_list().await.expect("usage");
        assert!(usage.providers.is_empty());
        let ack = client
            .restart_server(Some("settings".to_owned()))
            .await
            .expect("restart");
        assert_eq!(ack.reason.as_deref(), Some("settings"));
        client.close().await;
        let requests = server.await.expect("fake daemon task");
        assert_eq!(ack.request_id, request_message(&requests[3]).1);
    }

    #[test]
    fn forge_search_deadline_covers_parallel_lists_and_preserves_longer_timeouts() {
        let message =
            SessionInboundMessage::ForgeSearch(Box::new(paseo_protocol::ForgeSearchRequest {
                cwd: "/repo".into(),
                query: String::new(),
                kinds: None,
                limit: None,
                request_id: "search".into(),
            }));
        for (default, expected) in [(30, 60), (90, 90)] {
            assert_eq!(
                response_timeout(&message, Duration::from_secs(default)),
                Some(Duration::from_secs(expected))
            );
        }
    }

    #[tokio::test]
    async fn forge_search_correlates_responses() {
        let home = tempfile::tempdir().unwrap();
        const INFO: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","features":{"forgeSearch":true}}}}"#;
        let (listen, server) = scripted_daemon(INFO, |request| {
            let (kind, id) = request_message(request);
            assert_eq!(kind, "forge.search.request");
            assert_eq!(request["message"]["query"], "bug");
            ["other", id].into_iter().map(|request_id| {
                session_frame(serde_json::json!({
                    "type": "forge.search.response",
                    "payload": {"items": [], "authState": "cli_missing", "error": null, "requestId": request_id}
                }))
            }).collect()
        }).await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.supports_forge_search());
        let reply = client
            .forge_search(paseo_protocol::ForgeSearchRequest {
                cwd: "/repo".into(),
                query: "bug".into(),
                kinds: None,
                limit: None,
                request_id: "search".into(),
            })
            .await
            .unwrap();
        assert_eq!(reply.request_id, "search");
        assert_eq!(reply.auth_state.as_deref(), Some("cli_missing"));
        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn list_usage_reports_collects_updates_until_the_response() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(USAGE_SERVER_INFO_FRAME, |request| {
            let (message_type, request_id) = request_message(request);
            assert_eq!(message_type, "usage.list_reports.request");
            assert_eq!(request["message"]["forceRefresh"], true);
            vec![
                session_frame(serde_json::json!({
                    "type": "usage.list_reports.update",
                    "payload": {"requestId": "someone-else", "report": usage_report("other")},
                })),
                session_frame(serde_json::json!({
                    "type": "usage.list_reports.update",
                    "payload": {"requestId": request_id, "report": usage_report("claude:a")},
                })),
                session_frame(serde_json::json!({
                    "type": "usage.list_reports.update",
                    "payload": {"requestId": request_id, "report": usage_report("claude:b")},
                })),
                session_frame(serde_json::json!({
                    "type": "usage.list_reports.response",
                    "payload": {"requestId": request_id, "error": null},
                })),
            ]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(client.supports_usage_reports());
        assert!(client.supports_usage_report_updates());
        let reports = client
            .list_usage_reports(UsageListReportsRequestPayload {
                request_id: "req-usage".to_owned(),
                force_refresh: Some(true),
                ..Default::default()
            })
            .await
            .expect("usage reports");
        let ids: Vec<&str> = reports.iter().map(|report| report.id.as_str()).collect();
        assert_eq!(ids, ["claude:a", "claude:b"]);
        client.close().await;
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn list_usage_reports_surfaces_errors_and_unsupported_hosts() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = scripted_daemon(USAGE_SERVER_INFO_FRAME, |request| {
            let (_, request_id) = request_message(request);
            vec![session_frame(serde_json::json!({
                "type": "usage.list_reports.response",
                "payload": {"requestId": request_id, "error": "Usage is off on this host."},
            }))]
        })
        .await;
        let mut client = connect_fake(&listen, home.path()).await;
        match client
            .list_usage_reports(UsageListReportsRequestPayload {
                request_id: "req-usage".to_owned(),
                ..Default::default()
            })
            .await
        {
            Err(ClientError::Protocol { message }) => {
                assert_eq!(message, "Usage is off on this host.");
            }
            other => panic!("expected the response error, got {other:?}"),
        }
        client.close().await;
        server.await.expect("fake daemon task");

        let (listen, server) = scripted_daemon(OWNED_SERVER_INFO_FRAME, |_| Vec::new()).await;
        let mut client = connect_fake(&listen, home.path()).await;
        assert!(!client.supports_usage_reports());
        assert!(matches!(
            client
                .list_usage_reports(UsageListReportsRequestPayload {
                    request_id: "req-usage".to_owned(),
                    ..Default::default()
                })
                .await,
            Err(ClientError::Protocol { .. })
        ));
        client.close().await;
        assert!(
            server.await.expect("fake daemon task").is_empty(),
            "nothing is sent to a host without usage reports"
        );
    }
}
