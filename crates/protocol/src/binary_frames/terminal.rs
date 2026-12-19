//! Terminal stream frames (upstream `packages/protocol/src/binary-frames/terminal-wire.ts`
//! and `terminal.ts`).
//!
//! Layout: `[opcode u8][slot u8][payload...]`. The slot comes from a successful
//! `subscribe_terminal_response`. Opcodes `0x01..=0x08` do not overlap file transfer
//! (`0x10..=0x12`), plugin (`0x20..=0x22`), host route (`0x30`), frame transport
//! (`0x31`) or diff (`0x40..=0x4f`) frames.
//!
//! Payloads:
//! - `Output`, `Input`, `Restore`, `ReplayData`: raw terminal bytes (UTF-8 for `Input`).
//! - `Resize`: JSON [`TerminalStreamResize`].
//! - `Snapshot`: JSON [`crate::TerminalState`].
//! - `ReplayBegin`: JSON [`TerminalReplayMetadata`].
//! - `ReplayEnd`: empty.

use crate::{TerminalSizeIntent, TerminalState};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TerminalStreamOpcode {
    Output = 0x01,
    Input = 0x02,
    Resize = 0x03,
    Snapshot = 0x04,
    Restore = 0x05,
    ReplayBegin = 0x06,
    ReplayData = 0x07,
    ReplayEnd = 0x08,
}

impl TerminalStreamOpcode {
    pub const fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0x01 => Self::Output,
            0x02 => Self::Input,
            0x03 => Self::Resize,
            0x04 => Self::Snapshot,
            0x05 => Self::Restore,
            0x06 => Self::ReplayBegin,
            0x07 => Self::ReplayData,
            0x08 => Self::ReplayEnd,
            _ => return None,
        })
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Whether `byte` (the first byte of a binary message) is a terminal stream opcode.
pub const fn is_terminal_stream_opcode(byte: u8) -> bool {
    TerminalStreamOpcode::from_u8(byte).is_some()
}

/// A decoded terminal stream frame. The payload borrows the received message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalStreamFrame<'a> {
    pub opcode: TerminalStreamOpcode,
    pub slot: u8,
    pub payload: &'a [u8],
}

pub fn encode_terminal_stream_frame(
    opcode: TerminalStreamOpcode,
    slot: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + payload.len());
    bytes.extend([opcode.as_u8(), slot]);
    bytes.extend_from_slice(payload);
    bytes
}

/// Returns `None` for messages shorter than two bytes or with a non-terminal opcode.
pub fn decode_terminal_stream_frame(bytes: &[u8]) -> Option<TerminalStreamFrame<'_>> {
    let [opcode, slot, payload @ ..] = bytes else {
        return None;
    };
    Some(TerminalStreamFrame {
        opcode: TerminalStreamOpcode::from_u8(*opcode)?,
        slot: *slot,
        payload,
    })
}

fn positive_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    crate::json::positive_js_safe_u64(&number)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| serde::de::Error::custom("expected a positive integer"))
}

/// Upstream `TerminalReplayMetadataSchema`, the `ReplayBegin` payload.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalReplayMetadata {
    #[serde(deserialize_with = "positive_u32")]
    pub rows: u32,
    #[serde(deserialize_with = "positive_u32")]
    pub cols: u32,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub retained_history_lines: u64,
}

/// Upstream `TerminalStreamResizeSchema`, the `Resize` payload.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStreamResize {
    #[serde(deserialize_with = "positive_u32")]
    pub rows: u32,
    #[serde(deserialize_with = "positive_u32")]
    pub cols: u32,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub intent: Option<TerminalSizeIntent>,
}

fn encode_json<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("terminal frame payloads serialize")
}

/// Upstream accepts only a JSON object here (Zod object schemas).
fn decode_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Option<T> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value).ok()
}

pub fn encode_terminal_snapshot_payload(state: &TerminalState) -> Vec<u8> {
    encode_json(state)
}

pub fn decode_terminal_snapshot_payload(bytes: &[u8]) -> Option<TerminalState> {
    decode_json(bytes)
}

pub fn encode_terminal_resize_payload(resize: &TerminalStreamResize) -> Vec<u8> {
    encode_json(resize)
}

pub fn decode_terminal_resize_payload(bytes: &[u8]) -> Option<TerminalStreamResize> {
    decode_json(bytes)
}

pub fn encode_terminal_replay_metadata(metadata: &TerminalReplayMetadata) -> Vec<u8> {
    encode_json(metadata)
}

pub fn decode_terminal_replay_metadata(bytes: &[u8]) -> Option<TerminalReplayMetadata> {
    decode_json(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_upstream() {
        let frame = encode_terminal_stream_frame(TerminalStreamOpcode::Output, 7, b"hi");
        assert_eq!(frame, [0x01, 7, b'h', b'i']);
        let decoded = decode_terminal_stream_frame(&frame).unwrap();
        assert_eq!(decoded.opcode, TerminalStreamOpcode::Output);
        assert_eq!(decoded.slot, 7);
        assert_eq!(decoded.payload, b"hi");
        assert_eq!(
            decode_terminal_stream_frame(&[0x08, 255]).unwrap(),
            TerminalStreamFrame {
                opcode: TerminalStreamOpcode::ReplayEnd,
                slot: 255,
                payload: &[]
            }
        );
        for opcode in 1..=8 {
            assert!(is_terminal_stream_opcode(opcode));
            assert_eq!(
                TerminalStreamOpcode::from_u8(opcode).unwrap().as_u8(),
                opcode
            );
        }
        for other in [
            0x00, 0x09, 0x10, 0x11, 0x12, 0x20, 0x21, 0x22, 0x30, 0x31, 0x40,
        ] {
            assert!(!is_terminal_stream_opcode(other));
            assert_eq!(decode_terminal_stream_frame(&[other, 0, 1]), None);
        }
        assert_eq!(decode_terminal_stream_frame(&[0x01]), None);
        assert_eq!(decode_terminal_stream_frame(&[]), None);
    }

    #[test]
    fn json_payloads() {
        let resize =
            decode_terminal_resize_payload(br#"{"rows":24,"cols":80,"intent":"claim"}"#).unwrap();
        assert_eq!(
            resize,
            TerminalStreamResize {
                rows: 24,
                cols: 80,
                intent: Some(TerminalSizeIntent::Claim)
            }
        );
        assert_eq!(
            encode_terminal_resize_payload(&resize),
            br#"{"rows":24,"cols":80,"intent":"claim"}"#
        );
        assert_eq!(
            encode_terminal_resize_payload(&TerminalStreamResize {
                rows: 1,
                cols: 2,
                intent: None
            }),
            br#"{"rows":1,"cols":2}"#
        );
        for bad in [
            &br#"{"rows":0,"cols":80}"#[..],
            br#"{"rows":1.5,"cols":80}"#,
            br#"{"rows":24}"#,
            br#"{"rows":24,"cols":80,"intent":"other"}"#,
            br#"[24,80]"#,
            b"not json",
        ] {
            assert_eq!(decode_terminal_resize_payload(bad), None);
        }

        let metadata = TerminalReplayMetadata {
            rows: 30,
            cols: 100,
            retained_history_lines: 0,
        };
        let bytes = encode_terminal_replay_metadata(&metadata);
        assert_eq!(bytes, br#"{"rows":30,"cols":100,"retainedHistoryLines":0}"#);
        assert_eq!(decode_terminal_replay_metadata(&bytes), Some(metadata));
        assert_eq!(
            decode_terminal_replay_metadata(br#"{"rows":30,"cols":100,"retainedHistoryLines":-1}"#),
            None
        );
    }
}
