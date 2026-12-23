//! Plugin RPC frames. IDs and payloads borrow the received WebSocket message.
//! Terminal stream frames live in [`terminal`] and diff revisions in [`diff`].
use serde::{Deserialize, Serialize};

pub mod diff;
pub mod terminal;
pub use diff::*;
pub use terminal::*;

pub const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 100 * 1024 * 1024;

// Reserve the maximum host route prefix and plugin input prefix, even for events.
pub const MAX_PLUGIN_PAYLOAD_BYTES: usize =
    MAX_WEBSOCKET_MESSAGE_BYTES - (3 + 256) - (2 + 255 + 2 + 65535);

const EVENT: u8 = 0x20;
const OUTPUT: u8 = 0x21;
const INPUT: u8 = 0x22;

#[derive(Debug, PartialEq, Eq)]
pub enum PluginFrame<'a> {
    Event {
        subscription_id: &'a str,
        payload: &'a [u8],
    },
    Output {
        request_id: &'a str,
        payload: &'a [u8],
    },
    Input {
        request_id: &'a str,
        plugin_id: String,
        method: String,
        payload: &'a [u8],
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header<T> {
    plugin_id: T,
    method: T,
}

fn check_payload(payload: &[u8]) -> Result<(), &'static str> {
    if payload.len() > MAX_PLUGIN_PAYLOAD_BYTES {
        return Err("plugin payload too large");
    }
    Ok(())
}

fn encode(opcode: u8, id: &str, header: &[u8], payload: &[u8]) -> Result<Vec<u8>, &'static str> {
    check_payload(payload)?;
    let len = u8::try_from(id.len()).map_err(|_| "plugin frame ID too long")?;
    if len == 0 {
        return Err("missing plugin frame ID");
    }
    let header_len = u16::try_from(header.len()).map_err(|_| "plugin input header too long")?;
    let mut bytes = Vec::with_capacity(4 + id.len() + header.len() + payload.len());
    bytes.extend([opcode, len]);
    bytes.extend_from_slice(id.as_bytes());
    if opcode == INPUT {
        bytes.extend(header_len.to_be_bytes());
        bytes.extend_from_slice(header);
    }
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

pub fn encode_plugin_event_frame(
    subscription_id: &str,
    payload: &[u8],
) -> Result<Vec<u8>, &'static str> {
    encode(EVENT, subscription_id, &[], payload)
}

pub fn encode_plugin_output_frame(
    request_id: &str,
    payload: &[u8],
) -> Result<Vec<u8>, &'static str> {
    encode(OUTPUT, request_id, &[], payload)
}

pub fn encode_plugin_input_frame(
    request_id: &str,
    plugin_id: &str,
    method: &str,
    payload: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if plugin_id.is_empty() || method.is_empty() {
        return Err("missing plugin ID or method");
    }
    let header = serde_json::to_vec(&Header { plugin_id, method })
        .map_err(|_| "invalid plugin input header")?;
    encode(INPUT, request_id, &header, payload)
}

pub fn decode_plugin_frame(bytes: &[u8]) -> Result<PluginFrame<'_>, &'static str> {
    let &[opcode @ (EVENT | OUTPUT | INPUT), len, ref rest @ ..] = bytes else {
        return Err("unknown or truncated plugin frame");
    };
    if len == 0 {
        return Err("missing plugin frame ID");
    }
    let (id, body) = rest
        .split_at_checked(usize::from(len))
        .ok_or("truncated plugin frame ID")?;
    let id = std::str::from_utf8(id).map_err(|_| "invalid plugin frame ID")?;
    if opcode == INPUT {
        let [hi, lo, rest @ ..] = body else {
            return Err("missing plugin header length");
        };
        let (header, payload) = rest
            .split_at_checked(usize::from(u16::from_be_bytes([*hi, *lo])))
            .ok_or("truncated plugin header")?;
        check_payload(payload)?;
        // Serde also accepts positional arrays for structs. Upstream requires an object.
        if header.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err("expected plugin input object");
        }
        let Header { plugin_id, method }: Header<String> =
            serde_json::from_slice(header).map_err(|_| "invalid plugin input header")?;
        if plugin_id.is_empty() || method.is_empty() {
            return Err("missing plugin ID or method");
        }
        return Ok(PluginFrame::Input {
            request_id: id,
            plugin_id,
            method,
            payload,
        });
    }
    check_payload(body)?;
    Ok(if opcode == EVENT {
        PluginFrame::Event {
            subscription_id: id,
            payload: body,
        }
    } else {
        PluginFrame::Output {
            request_id: id,
            payload: body,
        }
    })
}
