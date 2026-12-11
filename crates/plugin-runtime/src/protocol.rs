use crate::{PluginError, PluginLogEntry, RpcMethodDescriptor, RuntimePluginBundle};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Version marker for the Rust-internal JSON-lines plugin-host protocol.
///
/// This protocol is internal to the paseo-rs Rust workspace. It is not
/// upstream Paseo's public Node.js plugin IPC and must not be treated as wire
/// compatible with it.
///
/// Framing: one UTF-8 JSON object per line on stdin/stdout. Commands are read
/// from stdin; events are written to stdout. The first command must be
/// `initialize`. `invoke` requests may be concurrent from the parent's point of
/// view. `shutdown` requests graceful cleanup and process exit after accepted
/// invocations have produced a `result` or `error` event. Unexpected EOF also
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
    Invoke {
        request_id: u64,
        method: String,
        input: Option<Value>,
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

fn deserialize_output_preserving_null<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginHostEvent {
    Ready {
        plugin_id: String,
        methods: Vec<RpcMethodDescriptor>,
    },
    Log {
        entry: PluginLogEntry,
    },
    Result {
        request_id: u64,
        #[serde(
            default,
            deserialize_with = "deserialize_output_preserving_null",
            skip_serializing_if = "Option::is_none"
        )]
        output: Option<Value>,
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
