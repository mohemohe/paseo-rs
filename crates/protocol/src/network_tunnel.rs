//! Binary frames carried by a WebSocket after the network tunnel handshake.
use std::fmt;

pub const VERSION: u8 = 1;
pub const HEADER_BYTES: usize = 16;
pub const MAX_DATA: usize = 64 * 1024;
pub const STREAM_WINDOW: u32 = 512 * 1024;
pub const CONNECTION_WINDOW: u32 = 4 * 1024 * 1024;
pub const MAX_STREAMS: usize = 256;

const MAX_HOST: usize = 1024;
const MAX_MESSAGE: usize = 1024;
const MAX_PING: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum CloseReason {
    Normal = 0,
    RemoteClosed = 1,
    ConnectRefused = 2,
    HostUnreachable = 3,
    DnsFailed = 4,
    PolicyDenied = 5,
    Timeout = 6,
    StreamLimitExceeded = 7,
    FlowControlError = 8,
    ProtocolError = 9,
    InternalError = 10,
    Reset = 11,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub stream_id: u32,
    pub flags: u16,
    pub payload: Payload,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    Open {
        host: String,
        port: u16,
    },
    Opened {
        initial_window_bytes: u32,
    },
    Data(Vec<u8>),
    WindowUpdate {
        credit_bytes: u32,
    },
    HalfClose,
    Close {
        reason: CloseReason,
        message: Option<String>,
    },
    Ping(Vec<u8>),
    Pong(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct CodecError {
    pub code: &'static str,
    pub message: String,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodecError {}

macro_rules! invalid {
    ($code:literal, $($args:tt)*) => {
        return Err(CodecError { code: $code, message: format!($($args)*) })
    };
}

impl TryFrom<u16> for CloseReason {
    type Error = CodecError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Normal,
            1 => Self::RemoteClosed,
            2 => Self::ConnectRefused,
            3 => Self::HostUnreachable,
            4 => Self::DnsFailed,
            5 => Self::PolicyDenied,
            6 => Self::Timeout,
            7 => Self::StreamLimitExceeded,
            8 => Self::FlowControlError,
            9 => Self::ProtocolError,
            10 => Self::InternalError,
            11 => Self::Reset,
            _ => invalid!("invalid_payload", "Unknown close reason: {value}"),
        })
    }
}

fn validate_data(len: usize) -> Result<(), CodecError> {
    if len > MAX_DATA {
        invalid!(
            "payload_too_large",
            "Data payload {len} exceeds max {MAX_DATA}"
        );
    }
    Ok(())
}

fn validate_credit(credit: u32) -> Result<(), CodecError> {
    if credit == 0 {
        invalid!("invalid_payload", "WindowUpdate creditBytes must be > 0");
    }
    Ok(())
}

fn check_ping_id(name: &str, id: u32) -> Result<(), CodecError> {
    if id != 0 {
        invalid!("invalid_stream_id", "{name} requires streamId === 0");
    }
    Ok(())
}

/// Flags occupy all 16 bits. Out-of-range flags (upstream `invalid_flags`)
/// and out-of-range stream IDs are unrepresentable in a Frame.
pub fn encode(frame: &Frame) -> Result<Vec<u8>, CodecError> {
    use Payload::*;
    let id = frame.stream_id;
    if id == 0 && !matches!(frame.payload, WindowUpdate { .. } | Ping(_) | Pong(_)) {
        invalid!("invalid_stream_id", "Stream frame requires streamId >= 1");
    }
    let mut out = vec![0; HEADER_BYTES];
    let kind = match &frame.payload {
        Open { host, port } => {
            if *port == 0 {
                invalid!("invalid_payload", "Invalid port: {port}");
            }
            if !(1..=MAX_HOST).contains(&host.len()) {
                invalid!("invalid_payload", "Invalid host length: {}", host.len());
            }
            out.extend(port.to_be_bytes());
            out.extend((host.len() as u16).to_be_bytes());
            out.extend_from_slice(host.as_bytes());
            1
        }
        Opened {
            initial_window_bytes,
        } => {
            out.extend(initial_window_bytes.to_be_bytes());
            2
        }
        Data(data) => {
            validate_data(data.len())?;
            out.extend_from_slice(data);
            3
        }
        WindowUpdate { credit_bytes } => {
            validate_credit(*credit_bytes)?;
            out.extend(credit_bytes.to_be_bytes());
            4
        }
        HalfClose => 5,
        Close { reason, message } => {
            let bytes = message.as_deref().unwrap_or_default().as_bytes();
            if bytes.len() > MAX_MESSAGE {
                invalid!(
                    "payload_too_large",
                    "Close message length {} exceeds max {MAX_MESSAGE}",
                    bytes.len()
                );
            }
            out.extend((*reason as u16).to_be_bytes());
            out.extend_from_slice(bytes);
            6
        }
        Ping(data) | Pong(data) => {
            let (name, kind) = if matches!(frame.payload, Ping(_)) {
                ("ping", 7)
            } else {
                ("pong", 8)
            };
            check_ping_id(name, id)?;
            if data.len() > MAX_PING {
                invalid!(
                    "payload_too_large",
                    "{name} payload length {} exceeds max {MAX_PING}",
                    data.len()
                );
            }
            out.extend_from_slice(data);
            kind
        }
    };
    let len = (out.len() - HEADER_BYTES) as u32;
    out[0] = VERSION;
    out[1] = kind;
    out[2..4].copy_from_slice(&frame.flags.to_be_bytes());
    out[4..8].copy_from_slice(&id.to_be_bytes());
    out[8..12].copy_from_slice(&len.to_be_bytes());
    Ok(out)
}

fn utf8(bytes: &[u8], label: &str) -> Result<String, CodecError> {
    // Match TextDecoder's default BOM handling.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_owned()),
        Err(_) => invalid!("invalid_utf8", "Invalid UTF-8 in {label}"),
    }
}

fn word(bytes: &[u8], name: &str) -> Result<u32, CodecError> {
    let Ok(value) = bytes.try_into() else {
        invalid!("invalid_payload", "{name} payload must be 4 bytes");
    };
    Ok(u32::from_be_bytes(value))
}

pub fn decode(bytes: &[u8]) -> Result<Frame, CodecError> {
    use Payload::*;
    let Some((header, data)) = bytes.split_at_checked(HEADER_BYTES) else {
        invalid!(
            "truncated_header",
            "Expected at least {HEADER_BYTES} bytes, got {}",
            bytes.len()
        );
    };
    if header[0] != VERSION {
        invalid!(
            "unsupported_version",
            "Unsupported network tunnel protocol version: {}",
            header[0]
        );
    }
    let kind = header[1];
    let flags = u16::from_be_bytes([header[2], header[3]]);
    let stream_id = u32::from_be_bytes(header[4..8].try_into().unwrap());
    let declared = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
    if header[12..] != [0; 4] {
        invalid!("invalid_reserved", "Reserved header bits must be 0");
    }
    let len = data.len();
    if len != declared {
        invalid!(
            "length_mismatch",
            "Header payloadLength {declared} does not match buffer payload length {len}"
        );
    }
    if stream_id == 0 && matches!(kind, 1..=3 | 5 | 6) {
        let name = ["", "Open", "Opened", "Data", "", "HalfClose", "Close"][kind as usize];
        invalid!("invalid_stream_id", "{name} requires streamId >= 1");
    }
    let payload = match kind {
        1 => {
            let &[a, b, c, d, ref host @ ..] = data else {
                invalid!("invalid_payload", "Open payload too short");
            };
            let port = u16::from_be_bytes([a, b]);
            let size = u16::from_be_bytes([c, d]) as usize;
            if port == 0 {
                invalid!("invalid_payload", "Invalid Open port: {port}");
            }
            if !(1..=MAX_HOST).contains(&size) {
                invalid!("invalid_payload", "Invalid Open host length: {size}");
            }
            if size != host.len() {
                invalid!(
                    "invalid_payload",
                    "Open payload length {len} does not match host length {size}"
                );
            }
            Open {
                host: utf8(host, "Open host")?,
                port,
            }
        }
        2 => Opened {
            initial_window_bytes: word(data, "Opened")?,
        },
        3 => {
            validate_data(len)?;
            Data(data.to_vec())
        }
        4 => {
            let credit_bytes = word(data, "WindowUpdate")?;
            validate_credit(credit_bytes)?;
            WindowUpdate { credit_bytes }
        }
        5 => {
            if len != 0 {
                invalid!("invalid_payload", "HalfClose payload must be empty");
            }
            HalfClose
        }
        6 => {
            let &[a, b, ref message @ ..] = data else {
                invalid!("invalid_payload", "Close payload too short");
            };
            if message.len() > MAX_MESSAGE {
                invalid!(
                    "payload_too_large",
                    "Close message exceeds max {MAX_MESSAGE} bytes"
                );
            }
            let reason = CloseReason::try_from(u16::from_be_bytes([a, b]))?;
            let message = (!message.is_empty())
                .then(|| utf8(message, "Close message"))
                .transpose()?;
            Close { reason, message }
        }
        7 | 8 => {
            let name = if kind == 7 { "ping" } else { "pong" };
            check_ping_id(name, stream_id)?;
            if len > MAX_PING {
                invalid!(
                    "payload_too_large",
                    "{name} payload exceeds max {MAX_PING} bytes"
                );
            }
            if kind == 7 {
                Ping(data.to_vec())
            } else {
                Pong(data.to_vec())
            }
        }
        _ => invalid!(
            "unknown_frame_type",
            "Unknown network tunnel frame type: {kind}"
        ),
    };
    Ok(Frame {
        stream_id,
        flags,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::{Payload::*, *};

    fn frame(stream_id: u32, payload: Payload) -> Frame {
        Frame {
            stream_id,
            flags: 0,
            payload,
        }
    }

    #[test]
    fn protocol_constants_and_wire_layout() {
        assert_eq!((VERSION, HEADER_BYTES, MAX_DATA), (1, 16, 65536));
        assert_eq!(
            (STREAM_WINDOW, CONNECTION_WINDOW, MAX_STREAMS),
            (524288, 4194304, 256)
        );
        let mut open = frame(
            0x01020304,
            Open {
                host: "::1".into(),
                port: 5173,
            },
        );
        open.flags = 0xdead;
        let expected = [
            1, 1, 0xde, 0xad, 1, 2, 3, 4, 0, 0, 0, 7, 0, 0, 0, 0, 0x14, 0x35, 0, 3, 58, 58, 49,
        ];
        assert_eq!(encode(&open).unwrap(), expected);
        let mut padded = vec![0; 5];
        padded.extend(expected);
        assert_eq!(decode(&padded[5..]).unwrap(), open);
    }

    #[test]
    fn frame_round_trips() {
        for (kind, frame) in [
            (
                1,
                frame(
                    1,
                    Open {
                        host: "localhost".into(),
                        port: 5173,
                    },
                ),
            ),
            (
                2,
                frame(
                    7,
                    Opened {
                        initial_window_bytes: STREAM_WINDOW,
                    },
                ),
            ),
            (3, frame(9, Data(vec![0, 1, 2, 254, 255]))),
            (3, frame(10, Data(vec![0xab; MAX_DATA]))),
            (3, frame(11, Data(vec![]))),
            (
                4,
                frame(
                    3,
                    WindowUpdate {
                        credit_bytes: 65536,
                    },
                ),
            ),
            (
                4,
                frame(
                    0,
                    WindowUpdate {
                        credit_bytes: 1048576,
                    },
                ),
            ),
            (5, frame(5, HalfClose)),
            (
                6,
                frame(
                    12,
                    Close {
                        reason: CloseReason::Normal,
                        message: None,
                    },
                ),
            ),
            (
                6,
                frame(
                    13,
                    Close {
                        reason: CloseReason::PolicyDenied,
                        message: Some("Destination blocked: metadata endpoint 🚫".into()),
                    },
                ),
            ),
            (7, frame(0, Ping(vec![]))),
            (7, frame(0, Ping(vec![1, 2, 3, 4, 5, 6, 7, 8]))),
            (8, frame(0, Pong(vec![8, 7, 6, 5, 4, 3, 2, 1]))),
        ] {
            let bytes = encode(&frame).unwrap();
            assert_eq!(&bytes[..4], &[1, kind, 0, 0]);
            assert_eq!(&bytes[8..12], &((bytes.len() - 16) as u32).to_be_bytes());
            assert_eq!(&bytes[12..16], &[0; 4]);
            assert_eq!(decode(&bytes).unwrap(), frame);
        }
        for reason in 0..=11 {
            assert_eq!(CloseReason::try_from(reason).unwrap() as u16, reason);
        }
    }

    #[test]
    fn invalid_frames_on_encode() {
        for (frame, code) in [
            (
                frame(
                    0,
                    Open {
                        host: "localhost".into(),
                        port: 80,
                    },
                ),
                "invalid_stream_id",
            ),
            (frame(0, Data(vec![1])), "invalid_stream_id"),
            (frame(0, HalfClose), "invalid_stream_id"),
            (
                frame(1, WindowUpdate { credit_bytes: 0 }),
                "invalid_payload",
            ),
            (
                frame(
                    1,
                    Open {
                        host: String::new(),
                        port: 80,
                    },
                ),
                "invalid_payload",
            ),
            (
                frame(
                    1,
                    Open {
                        host: "localhost".into(),
                        port: 0,
                    },
                ),
                "invalid_payload",
            ),
            (
                frame(
                    1,
                    Open {
                        host: "a".repeat(1025),
                        port: 80,
                    },
                ),
                "invalid_payload",
            ),
            (frame(1, Data(vec![0; MAX_DATA + 1])), "payload_too_large"),
            (frame(0, Pong(vec![0; 65])), "payload_too_large"),
            (
                frame(
                    1,
                    Close {
                        reason: CloseReason::Reset,
                        message: Some("a".repeat(1025)),
                    },
                ),
                "payload_too_large",
            ),
        ] {
            assert_eq!(encode(&frame).unwrap_err().code, code);
        }
    }

    #[test]
    fn malformed_headers_and_payloads() {
        assert_eq!(decode(&[0; 15]).unwrap_err().code, "truncated_header");
        for (index, value, code) in [
            (0, 2, "unsupported_version"),
            (1, 99, "unknown_frame_type"),
            (11, 4, "length_mismatch"),
            (7, 0, "invalid_stream_id"),
            (1, 7, "invalid_stream_id"),
            (15, 1, "invalid_reserved"),
        ] {
            let mut bytes = encode(&frame(1, HalfClose)).unwrap();
            bytes[index] = value;
            assert_eq!(decode(&bytes).unwrap_err().code, code);
        }
        for (kind, data, code) in [
            (1, vec![0, 80, 0, 2, 65], "invalid_payload"),
            (1, vec![0, 80, 0, 1, 255], "invalid_utf8"),
            (2, vec![0; 3], "invalid_payload"),
            (3, vec![0; MAX_DATA + 1], "payload_too_large"),
            (4, vec![0; 4], "invalid_payload"),
            (5, vec![1], "invalid_payload"),
            (6, vec![0, 12], "invalid_payload"),
            (6, vec![0, 10, 255, 254], "invalid_utf8"),
            (6, vec![0; 1027], "payload_too_large"),
            (7, vec![0; 65], "payload_too_large"),
        ] {
            let mut bytes = encode(&frame(1, HalfClose)).unwrap();
            bytes[1] = kind;
            if kind == 7 {
                bytes[7] = 0;
            }
            bytes[8..12].copy_from_slice(&(data.len() as u32).to_be_bytes());
            bytes.extend(data);
            assert_eq!(decode(&bytes).unwrap_err().code, code);
        }
    }

    #[test]
    fn arbitrary_short_inputs_do_not_panic() {
        let mut seed = 0x12345678u32;
        for i in 0..200 {
            let bytes: Vec<_> = (0..i % 40)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    seed as u8
                })
                .collect();
            let _ = decode(&bytes);
        }
    }
}
