use crate::{PluginError, PluginLogEntry, RpcMethodDescriptor, RuntimePluginBundle};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LifecycleCapabilities {
    pub hooks: Vec<String>,
    pub worktree_manager: Option<WorktreeManagerCapabilities>,
    /// The ids of the ways to sign in that the plugin adds, in order.
    #[serde(default)]
    pub access_authenticators: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeManagerCapabilities {
    pub create: bool,
    pub remove: bool,
    pub restore: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginProviderInstallationMetadata {
    pub install_url: Option<String>,
    pub update_url: Option<String>,
    pub has_inspect: bool,
    pub has_check_for_updates: bool,
    pub has_update: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginProviderMetadata {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    /// An SVG file of the plugin. The daemon puts its contents here.
    pub icon: Option<String>,
    pub docs_url: Option<String>,
    pub requires_configuration: Option<bool>,
    pub catalog_refresh: Option<String>,
    pub has_catalog_cache_key: bool,
    pub has_status: bool,
    pub installation: Option<PluginProviderInstallationMetadata>,
    pub command: Option<Vec<String>>,
    pub launch_wrap: Option<bool>,
    pub authentication: Option<paseo_protocol::AuthenticationLink>,
    pub instance: Option<PluginProviderInstanceMetadata>,
}

/// What the daemon can ask about the instances of a provider. The hooks and the schema of the
/// settings stay in the plugin.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginProviderInstanceMetadata {
    pub fields: Option<Vec<Value>>,
    /// Upstream `WorkerInstanceOperation`.
    pub operations: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUsageSourceMetadata {
    pub id: String,
    pub label: String,
    pub provider: Option<String>,
    pub providers: Option<Vec<String>>,
    pub locator_env_keys: Option<Vec<String>>,
    pub icon: Option<String>,
    pub refresh: Option<String>,
    pub cache_ttl_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginTunnelProviderMetadata {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub docs_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginAuthenticationSourceMetadata {
    #[serde(flatten)]
    pub source: paseo_protocol::AuthSourceMetadata,
    /// Sources with the same one share a login.
    #[serde(default)]
    pub credential_binding_key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeManagerMethod {
    Create,
    Remove,
    Restore,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleReply {
    Ok(Option<Value>),
    Error(String),
}

/// Version marker for the Rust-internal JSON-lines plugin-host protocol.
///
/// This protocol is internal to the paseo-rs Rust workspace. It is not
/// upstream Paseo's public Node.js plugin IPC and must not be treated as wire
/// compatible with it.
///
/// Framing: one UTF-8 JSON object per line on stdin/stdout. Commands are read
/// from stdin; events are written to stdout. The first command must be
/// `initialize`. `invoke` requests may be concurrent from the parent's point of
/// view. A successful `subscribe` returns a null result before any events.
/// Its request ID identifies the subscription until `release` or closure.
/// `shutdown` requests graceful cleanup and process exit after accepted
/// invocations have produced a result or error. Unexpected EOF also
/// triggers the same graceful cleanup; requests that could not complete receive
/// an `error` event rather than being silently treated as successful.
pub const PLUGIN_HOST_PROTOCOL: &str = "paseo-rs/plugin-host-jsonl/1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginHostCommand {
    Initialize {
        protocol: String,
        plugin_id: String,
        bundle: RuntimePluginBundle,
        /// Host-scoped settings storage for this plugin,
        /// `<paseo_home>/plugin-settings/<pluginId>`. Without it,
        /// `registerSettings` fails like upstream's plugin process.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings_directory: Option<PathBuf>,
        /// The id of the daemon, for the addresses of its agents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    /// Who causes the next command, as `{account, origin}`. Without it, that is the daemon.
    /// With a `scope`, the handler gets a `paseo` of its own, whose events are
    /// [`PluginHostEvent::Scoped`] by that number.
    Caller {
        caller: Value,
    },
    #[serde(rename = "hook.cancel")]
    HookCancel {
        request_id: u64,
    },
    #[serde(rename = "worktree.cancel")]
    WorktreeCancel {
        request_id: u64,
    },
    Hook {
        request_id: u64,
        name: String,
        payload: Value,
    },
    #[serde(rename = "agent.open")]
    AgentOpen {
        request_id: u64,
        payload: Value,
    },
    #[serde(rename = "agent.tool.call")]
    AgentToolCall {
        request_id: u64,
        payload: Value,
    },
    #[serde(rename = "agent.tool.detach")]
    AgentToolDetach {
        request_id: u64,
        payload: Value,
    },
    #[serde(rename = "worktree.create")]
    WorktreeCreate {
        request_id: u64,
        payload: Value,
    },
    #[serde(rename = "worktree.remove")]
    WorktreeRemove {
        request_id: u64,
        payload: Value,
    },
    #[serde(rename = "worktree.restore")]
    WorktreeRestore {
        request_id: u64,
        payload: Value,
    },
    Invoke {
        request_id: u64,
        method: String,
        #[serde(
            default,
            deserialize_with = "deserialize_preserving_null",
            skip_serializing_if = "Option::is_none"
        )]
        input: Option<Value>,
    },
    Subscribe {
        request_id: u64,
        method: String,
        #[serde(
            default,
            deserialize_with = "deserialize_preserving_null",
            skip_serializing_if = "Option::is_none"
        )]
        input: Option<Value>,
    },
    NotificationSendResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    TimelineAppendResult {
        request_id: u64,
        result: Result<paseo_protocol::AgentTimelineCursor, String>,
    },
    TimelineRefetchResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    AgentSendResult {
        request_id: u64,
        result: Result<(), String>,
    },
    RespondPermissionResult {
        request_id: u64,
        result: Result<(), String>,
    },
    PaseoCallResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    PaseoSubscribeResult {
        subscription_id: u64,
        result: Result<Value, String>,
    },
    PaseoEvent {
        subscription_id: u64,
        event: Value,
    },
    PaseoSubscriptionClosed {
        subscription_id: u64,
        error: Option<String>,
    },
    #[serde(rename = "provider.status")]
    ProviderStatus {
        request_id: u64,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.installation.inspect")]
    ProviderInstallationInspect {
        request_id: u64,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.installation.check_updates")]
    ProviderInstallationCheckUpdates {
        request_id: u64,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.installation.update")]
    ProviderInstallationUpdate {
        request_id: u64,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.installation.cancel")]
    ProviderInstallationCancel {
        request_id: u64,
    },
    #[serde(rename = "provider.instance")]
    ProviderInstance {
        request_id: u64,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.catalog_key")]
    ProviderCatalogKey {
        request_id: u64,
        provider_id: String,
        options: Value,
    },
    #[serde(rename = "provider.catalog")]
    ProviderCatalog {
        request_id: u64,
        provider_id: String,
        options: Value,
    },
    #[serde(rename = "provider.connect")]
    ProviderConnect {
        connection_id: String,
        provider_id: String,
        request: Value,
    },
    #[serde(rename = "provider.send")]
    ProviderSend {
        connection_id: String,
        acceptance_id: String,
        input: Value,
    },
    #[serde(rename = "provider.close")]
    ProviderClose {
        connection_id: String,
    },
    #[serde(rename = "usage.fetch")]
    UsageFetch {
        request_id: u64,
        source_id: String,
        input: Value,
    },
    #[serde(rename = "usage.discover")]
    UsageDiscover {
        request_id: u64,
        source_id: String,
        scope: Value,
    },
    #[serde(rename = "auth.call")]
    AuthCall {
        request_id: u64,
        source_id: String,
        operation: String,
        input: Value,
    },
    /// Nobody waits for the answer of an `auth.call` anymore.
    #[serde(rename = "auth.cancel")]
    AuthCancel {
        request_id: u64,
    },
    #[serde(rename = "auth.cancel_attempt")]
    AuthCancelAttempt {
        attempt_id: String,
    },
    #[serde(rename = "auth.response")]
    AuthResponse {
        request_id: u64,
        result: Result<Value, String>,
    },
    /// A source of any plugin changed.
    #[serde(rename = "auth.changed")]
    AuthChanged {
        source_id: String,
    },
    Release {
        subscription_id: u64,
    },
    Shutdown {
        request_id: u64,
    },
}

impl PluginHostCommand {
    pub fn initialize(plugin_id: impl Into<String>, bundle: RuntimePluginBundle) -> Self {
        Self::initialize_for_daemon(plugin_id, bundle, None, None)
    }

    pub fn initialize_for_daemon(
        plugin_id: impl Into<String>,
        bundle: RuntimePluginBundle,
        settings_directory: Option<PathBuf>,
        server_id: Option<String>,
    ) -> Self {
        Self::Initialize {
            protocol: PLUGIN_HOST_PROTOCOL.to_owned(),
            plugin_id: plugin_id.into(),
            bundle,
            settings_directory,
            server_id,
        }
    }
}

fn deserialize_preserving_null<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

fn encode_bytes<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(bytes))
}

fn decode_bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    STANDARD
        .decode(String::deserialize(deserializer)?)
        .map_err(serde::de::Error::custom)
}

/// A plugin value is either JSON (including omitted and null) or raw bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum PluginOutput {
    Json(Option<Value>),
    Binary(Vec<u8>),
}

// Keep event data at the same envelope depth as RPC results, so the same JSON
// recursion budget applies to both. Binary data never shares a tag with JSON.
impl Serialize for PluginOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Json(Some(value)) => map.serialize_entry("event", value)?,
            Self::Json(None) => {}
            Self::Binary(bytes) => map.serialize_entry("bytes", &STANDARD.encode(bytes))?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PluginOutput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Payload {
            #[serde(default, deserialize_with = "deserialize_preserving_null")]
            event: Option<Value>,
            #[serde(default)]
            bytes: Option<String>,
        }
        let Payload { event, bytes } = Payload::deserialize(deserializer)?;
        match (event, bytes) {
            (None, Some(bytes)) => STANDARD
                .decode(bytes)
                .map(Self::Binary)
                .map_err(serde::de::Error::custom),
            (event, None) => Ok(Self::Json(event)),
            _ => Err(serde::de::Error::custom("mixed plugin event payloads")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginHostEvent {
    Ready {
        plugin_id: String,
        methods: Vec<RpcMethodDescriptor>,
        #[serde(default)]
        lifecycle: LifecycleCapabilities,
        #[serde(default)]
        providers: Vec<PluginProviderMetadata>,
        #[serde(default)]
        usage_sources: Vec<PluginUsageSourceMetadata>,
        #[serde(default)]
        tunnel_providers: Vec<PluginTunnelProviderMetadata>,
        #[serde(default)]
        authentication_sources: Vec<PluginAuthenticationSourceMetadata>,
    },
    LifecycleChanged {
        lifecycle: LifecycleCapabilities,
    },
    LifecycleCanceled {
        request_id: u64,
    },
    LifecycleResult {
        request_id: u64,
        #[serde(flatten)]
        reply: LifecycleReply,
    },
    Log {
        entry: PluginLogEntry,
    },
    Result {
        request_id: u64,
        #[serde(
            default,
            deserialize_with = "deserialize_preserving_null",
            skip_serializing_if = "Option::is_none"
        )]
        output: Option<Value>,
    },
    BinaryResult {
        request_id: u64,
        #[serde(serialize_with = "encode_bytes", deserialize_with = "decode_bytes")]
        output: Vec<u8>,
    },
    /// Worker-originated request. Only the supervisor knows the plugin identity.
    NotificationSend {
        request_id: u64,
        input: Value,
    },
    TimelineAppend {
        request_id: u64,
        agent_id: String,
        item: paseo_protocol::AgentTimelineAppendItem,
    },
    TimelineRefetch {
        request_id: u64,
        agent_id: String,
        options: Value,
    },
    AgentSend {
        request_id: u64,
        agent_id: String,
        text: String,
        options: Option<Value>,
    },
    RespondToPermission {
        request_id: u64,
        agent_id: String,
        permission_request_id: String,
        response: paseo_protocol::AgentPermissionResponse,
    },
    PaseoCall {
        request_id: u64,
        method: String,
        payload: Value,
    },
    PaseoSubscribe {
        request_id: u64,
        method: String,
        payload: Value,
    },
    PaseoRelease {
        subscription_id: u64,
    },
    /// What the plugin wants for the caller of a call.
    Scoped {
        call: u64,
        event: Box<PluginHostEvent>,
    },
    SubscriptionEvent {
        subscription_id: u64,
        #[serde(flatten)]
        event: PluginOutput,
    },
    SubscriptionClosed {
        subscription_id: u64,
        error: Option<String>,
    },
    ProviderInstallationReport {
        request_id: u64,
        report: Value,
    },
    ProviderConnected {
        connection_id: String,
        version: u32,
        capabilities: Vec<String>,
    },
    ProviderConnectFailed {
        connection_id: String,
        error: String,
    },
    ProviderAccepted {
        connection_id: String,
        acceptance_id: String,
    },
    ProviderRejected {
        connection_id: String,
        acceptance_id: String,
        error: String,
    },
    ProviderEvent {
        connection_id: String,
        event: Value,
    },
    ProviderClosed {
        connection_id: String,
        error: Option<String>,
    },
    /// What an authentication source or its user wants from the daemon.
    AuthRequest {
        request_id: u64,
        operation: String,
        input: Value,
    },
    AuthAbort {
        request_id: u64,
    },
    TunnelProvidersChanged {
        tunnel_providers: Vec<PluginTunnelProviderMetadata>,
    },
    /// A host-scoped settings file was saved, reset or migrated.
    #[serde(rename = "settings.changed")]
    SettingsChanged {
        settings_id: String,
    },
    Error {
        request_id: Option<u64>,
        error: PluginError,
    },
    ShutdownComplete {
        request_id: u64,
        cleanup_error: Option<PluginError>,
    },
}
