use crate::{PluginError, PluginLogEntry, RpcMethodDescriptor, RuntimePluginBundle};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LifecycleCapabilities {
    pub hooks: Vec<String>,
    pub worktree_manager: Option<WorktreeManagerCapabilities>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeManagerCapabilities {
    pub create: bool,
    pub remove: bool,
    pub restore: bool,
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
    Release {
        subscription_id: u64,
    },
    Shutdown {
        request_id: u64,
    },
}

impl PluginHostCommand {
    pub fn initialize(plugin_id: impl Into<String>, bundle: RuntimePluginBundle) -> Self {
        Self::Initialize {
            protocol: PLUGIN_HOST_PROTOCOL.to_owned(),
            plugin_id: plugin_id.into(),
            bundle,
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
    SubscriptionEvent {
        subscription_id: u64,
        #[serde(flatten)]
        event: PluginOutput,
    },
    SubscriptionClosed {
        subscription_id: u64,
        error: Option<String>,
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
