//! File-transfer binary frames (`file.upload.request`'s bytes).
//!
//! Upstream: `packages/protocol/src/binary-frames/file-transfer-wire.ts` (v0.20.3). Each frame
//! is one raw WebSocket binary message:
//!
//! - `FileBegin`: `[0x10][u8 idLen][requestId utf-8][u16 BE metaLen][metadata JSON]`
//! - `FileChunk`: `[0x11][u8 idLen][requestId utf-8][raw bytes]`
//! - `FileEnd`: `[0x12][u8 idLen][requestId utf-8]`
//!
//! Decoding returns `None` wherever upstream's `decodeFileTransferFrame` returns `null`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Upstream `FileTransferOpcode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FileTransferOpcode {
    FileBegin = 0x10,
    FileChunk = 0x11,
    FileEnd = 0x12,
}

impl FileTransferOpcode {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x10 => Some(Self::FileBegin),
            0x11 => Some(Self::FileChunk),
            0x12 => Some(Self::FileEnd),
            _ => None,
        }
    }
}

/// Upstream `FileBeginMetadata`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileBeginMetadata {
    pub mime: String,
    pub size: u64,
    pub encoding: FileTransferEncoding,
    pub modified_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileTransferEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "binary")]
    Binary,
}

/// One decoded file-transfer frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileTransferFrame {
    Begin {
        request_id: String,
        metadata: FileBeginMetadata,
    },
    Chunk {
        request_id: String,
        payload: Vec<u8>,
    },
    End {
        request_id: String,
    },
}

impl FileTransferFrame {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Begin { request_id, .. }
            | Self::Chunk { request_id, .. }
            | Self::End { request_id } => request_id,
        }
    }

    pub fn opcode(&self) -> FileTransferOpcode {
        match self {
            Self::Begin { .. } => FileTransferOpcode::FileBegin,
            Self::Chunk { .. } => FileTransferOpcode::FileChunk,
            Self::End { .. } => FileTransferOpcode::FileEnd,
        }
    }
}

/// Why a frame could not be encoded (upstream throws `RangeError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileTransferEncodeError {
    /// "File transfer requestId is required"
    EmptyRequestId,
    /// "File transfer requestId is too long" (more than 255 UTF-8 bytes)
    RequestIdTooLong,
    /// "FileBegin metadata is too long" (more than 65535 bytes of JSON)
    MetadataTooLong,
}

impl std::fmt::Display for FileTransferEncodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::EmptyRequestId => "File transfer requestId is required",
            Self::RequestIdTooLong => "File transfer requestId is too long",
            Self::MetadataTooLong => "FileBegin metadata is too long",
        })
    }
}

impl std::error::Error for FileTransferEncodeError {}

fn encode_request_id(request_id: &str) -> Result<&[u8], FileTransferEncodeError> {
    let bytes = request_id.as_bytes();
    if bytes.is_empty() {
        return Err(FileTransferEncodeError::EmptyRequestId);
    }
    if bytes.len() > 0xff {
        return Err(FileTransferEncodeError::RequestIdTooLong);
    }
    Ok(bytes)
}

fn frame_header(opcode: FileTransferOpcode, request_id: &[u8], extra: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + request_id.len() + extra);
    bytes.push(opcode as u8);
    // `encode_request_id` bounds the length to one byte.
    bytes.push(u8::try_from(request_id.len()).unwrap_or(u8::MAX));
    bytes.extend_from_slice(request_id);
    bytes
}

/// Upstream `encodeFileTransferFrame` for `FileBegin`.
pub fn encode_file_begin(
    request_id: &str,
    metadata: &FileBeginMetadata,
) -> Result<Vec<u8>, FileTransferEncodeError> {
    let request_id = encode_request_id(request_id)?;
    let metadata = serde_json::to_vec(metadata).expect("file metadata serializes");
    let metadata_len =
        u16::try_from(metadata.len()).map_err(|_| FileTransferEncodeError::MetadataTooLong)?;
    let mut bytes = frame_header(
        FileTransferOpcode::FileBegin,
        request_id,
        2 + metadata.len(),
    );
    bytes.extend_from_slice(&metadata_len.to_be_bytes());
    bytes.extend_from_slice(&metadata);
    Ok(bytes)
}

/// Upstream `encodeFileTransferFrame` for `FileChunk`.
pub fn encode_file_chunk(
    request_id: &str,
    payload: &[u8],
) -> Result<Vec<u8>, FileTransferEncodeError> {
    let request_id = encode_request_id(request_id)?;
    let mut bytes = frame_header(FileTransferOpcode::FileChunk, request_id, payload.len());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

/// Upstream `encodeFileTransferFrame` for `FileEnd`.
pub fn encode_file_end(request_id: &str) -> Result<Vec<u8>, FileTransferEncodeError> {
    let request_id = encode_request_id(request_id)?;
    Ok(frame_header(FileTransferOpcode::FileEnd, request_id, 0))
}

/// Upstream `decodeFileTransferFrame`: `None` for anything that is not a well-formed
/// file-transfer frame.
pub fn decode_file_transfer_frame(bytes: &[u8]) -> Option<FileTransferFrame> {
    if bytes.len() < 2 {
        return None;
    }
    let opcode = FileTransferOpcode::from_byte(bytes[0])?;
    let request_id_len = usize::from(bytes[1]);
    if request_id_len == 0 || request_id_len > bytes.len() - 2 {
        return None;
    }
    // Upstream's TextDecoder replaces invalid UTF-8 rather than failing.
    let request_id = String::from_utf8_lossy(&bytes[2..2 + request_id_len]).into_owned();
    let body = &bytes[2 + request_id_len..];
    match opcode {
        FileTransferOpcode::FileBegin => {
            if body.len() < 2 {
                return None;
            }
            let metadata_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
            if metadata_len != body.len() - 2 {
                return None;
            }
            let metadata = parse_file_begin_metadata(&body[2..])?;
            Some(FileTransferFrame::Begin {
                request_id,
                metadata,
            })
        }
        FileTransferOpcode::FileChunk => Some(FileTransferFrame::Chunk {
            request_id,
            payload: body.to_vec(),
        }),
        FileTransferOpcode::FileEnd => body
            .is_empty()
            .then_some(FileTransferFrame::End { request_id }),
    }
}

/// Upstream `parseFileBeginMetadata`: `mime` non-empty, `size` a non-negative integer,
/// `encoding` `utf-8` or `binary`, `modifiedAt` a string, and optional string `revision` and
/// `fileName`. Unknown keys are dropped.
fn parse_file_begin_metadata(bytes: &[u8]) -> Option<FileBeginMetadata> {
    let Value::Object(record) = serde_json::from_slice::<Value>(bytes).ok()? else {
        return None;
    };
    let mime = record.get("mime")?.as_str()?;
    if mime.is_empty() {
        return None;
    }
    let size = record.get("size")?;
    let size = size.as_u64().or_else(|| {
        let float = size.as_f64()?;
        (float.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&float))
            .then_some(float as u64)
    })?;
    let encoding = match record.get("encoding")?.as_str()? {
        "utf-8" => FileTransferEncoding::Utf8,
        "binary" => FileTransferEncoding::Binary,
        _ => return None,
    };
    let modified_at = record.get("modifiedAt")?.as_str()?.to_owned();
    let optional_string = |key: &str| -> Option<Option<String>> {
        match record.get(key) {
            None => Some(None),
            Some(Value::String(value)) => Some(Some(value.clone())),
            Some(_) => None,
        }
    };
    Some(FileBeginMetadata {
        mime: mime.to_owned(),
        size,
        encoding,
        modified_at,
        revision: optional_string("revision")?,
        file_name: optional_string("fileName")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> FileBeginMetadata {
        FileBeginMetadata {
            mime: "image/png".to_owned(),
            size: 3,
            encoding: FileTransferEncoding::Binary,
            modified_at: "2026-12-13T00:00:00.000Z".to_owned(),
            revision: None,
            file_name: Some("a.png".to_owned()),
        }
    }

    #[test]
    fn begin_frame_layout_matches_upstream() {
        let bytes = encode_file_begin("r1", &metadata()).unwrap();
        let json = br#"{"mime":"image/png","size":3,"encoding":"binary","modifiedAt":"2026-12-13T00:00:00.000Z","fileName":"a.png"}"#;
        let mut expected = vec![0x10, 2, b'r', b'1'];
        expected.extend_from_slice(&u16::try_from(json.len()).unwrap().to_be_bytes());
        expected.extend_from_slice(json);
        assert_eq!(bytes, expected);
        assert_eq!(
            decode_file_transfer_frame(&bytes),
            Some(FileTransferFrame::Begin {
                request_id: "r1".to_owned(),
                metadata: metadata(),
            })
        );
    }

    #[test]
    fn chunk_and_end_frames_round_trip() {
        let chunk = encode_file_chunk("r1", &[1, 2, 3]).unwrap();
        assert_eq!(chunk, vec![0x11, 2, b'r', b'1', 1, 2, 3]);
        assert_eq!(
            decode_file_transfer_frame(&chunk),
            Some(FileTransferFrame::Chunk {
                request_id: "r1".to_owned(),
                payload: vec![1, 2, 3],
            })
        );
        let end = encode_file_end("r1").unwrap();
        assert_eq!(end, vec![0x12, 2, b'r', b'1']);
        assert_eq!(
            decode_file_transfer_frame(&end),
            Some(FileTransferFrame::End {
                request_id: "r1".to_owned()
            })
        );
    }

    #[test]
    fn malformed_frames_decode_to_none() {
        // Too short, unknown opcode, empty or overlong request id.
        assert_eq!(decode_file_transfer_frame(&[0x10]), None);
        assert_eq!(decode_file_transfer_frame(&[0x20, 1, b'a']), None);
        assert_eq!(decode_file_transfer_frame(&[0x11, 0]), None);
        assert_eq!(decode_file_transfer_frame(&[0x11, 5, b'a']), None);
        // FileEnd with a body.
        assert_eq!(decode_file_transfer_frame(&[0x12, 1, b'a', 0]), None);
        // FileBegin whose metadata length does not cover the rest of the frame.
        assert_eq!(
            decode_file_transfer_frame(&[0x10, 1, b'a', 0, 5, b'{', b'}']),
            None
        );
        // Metadata with an empty mime or a negative size.
        for json in [
            r#"{"mime":"","size":1,"encoding":"binary","modifiedAt":"x"}"#,
            r#"{"mime":"a/b","size":-1,"encoding":"binary","modifiedAt":"x"}"#,
            r#"{"mime":"a/b","size":1.5,"encoding":"binary","modifiedAt":"x"}"#,
            r#"{"mime":"a/b","size":1,"encoding":"base64","modifiedAt":"x"}"#,
            r#"{"mime":"a/b","size":1,"encoding":"binary"}"#,
            r#"{"mime":"a/b","size":1,"encoding":"binary","modifiedAt":"x","fileName":3}"#,
        ] {
            let mut frame = vec![0x10, 1, b'a'];
            frame.extend_from_slice(&u16::try_from(json.len()).unwrap().to_be_bytes());
            frame.extend_from_slice(json.as_bytes());
            assert_eq!(decode_file_transfer_frame(&frame), None, "{json}");
        }
    }

    #[test]
    fn request_id_limits_match_upstream() {
        assert_eq!(
            encode_file_end(""),
            Err(FileTransferEncodeError::EmptyRequestId)
        );
        assert_eq!(
            encode_file_end(&"a".repeat(256)),
            Err(FileTransferEncodeError::RequestIdTooLong)
        );
        assert!(encode_file_end(&"a".repeat(255)).is_ok());
    }
}
