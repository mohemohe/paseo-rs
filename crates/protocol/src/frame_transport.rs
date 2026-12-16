//! Paseo application frames. Each compressed message is an independent RFC 1951 stream.
pub use crate::binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES as MAX_LOGICAL_MESSAGE_BYTES;
use std::fmt;

pub const FRAME_CODEC_DEFLATE_RAW: &str = "deflate-raw";
pub const FRAME_TRANSPORT_OPCODE: u8 = 0x31;
pub const DEFAULT_COMPRESSION_THRESHOLD_BYTES: usize = 1024;
pub const DAEMON_OUTBOUND_FRAME_BYTES: usize = 512 * 1024;
pub const DEFAULT_FRAME_BYTES: usize = 32 * 1024 * 1024;
const HEADER: usize = 4;
const START: u8 = 1;
const END: u8 = 2;
const ENCODED: u8 = 4;
const FLAGS: u8 = START | END | ENCODED;

pub fn supported_frame_codecs() -> &'static [&'static str] {
    &[FRAME_CODEC_DEFLATE_RAW]
}

pub fn select_frame_codec(preferred: &[String], offered: &[String]) -> Option<String> {
    preferred
        .iter()
        .find(|id| supported_frame_codecs().contains(&id.as_str()) && offered.contains(id))
        .cloned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogicalMessage {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFrame {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameTransportConfig {
    pub chunking: bool,
    pub codec: Option<String>,
    pub max_frame_bytes: usize,
    pub compression_threshold_bytes: usize,
    pub max_message_bytes: usize,
}

impl FrameTransportConfig {
    pub fn plain() -> Self {
        Self {
            chunking: false,
            codec: None,
            max_frame_bytes: DEFAULT_FRAME_BYTES,
            compression_threshold_bytes: DEFAULT_COMPRESSION_THRESHOLD_BYTES,
            max_message_bytes: MAX_LOGICAL_MESSAGE_BYTES,
        }
    }
    fn compressed(&self) -> bool {
        self.codec.as_deref() == Some(FRAME_CODEC_DEFLATE_RAW)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameTransportError {
    TooLarge,
    InvalidBudget,
    InvalidHeader,
    MissingCodec,
    ChunkingDisabled,
    InvalidSequence,
    InvalidUtf8,
    InvalidDeflate,
    Truncated,
    TrailingData,
}
use FrameTransportError::*;

impl fmt::Display for FrameTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TooLarge => "logical message too large",
            InvalidBudget => "no room for chunk payload",
            InvalidHeader => "invalid chunk header",
            MissingCodec => "deflate-raw was not negotiated",
            ChunkingDisabled => "chunking was not negotiated",
            InvalidSequence => "invalid chunk sequence",
            InvalidUtf8 => "invalid UTF-8",
            InvalidDeflate => "invalid raw DEFLATE stream",
            Truncated => "truncated DEFLATE stream",
            TrailingData => "trailing DEFLATE data",
        })
    }
}

impl std::error::Error for FrameTransportError {}
type TransportResult<T> = Result<T, FrameTransportError>;

// v0.20.3 host-route.ts uses a big-endian UTF-8 route ID length.
fn routes_encoded(bytes: &[u8]) -> bool {
    let [0x30, hi, lo, rest @ ..] = bytes else {
        return false;
    };
    let n = u16::from_be_bytes([*hi, *lo]) as usize;
    if !(1..=256).contains(&n) || rest.len() < n {
        return false;
    }
    let (id, inner) = rest.split_at(n);
    inner.len() > HEADER
        && inner.len() <= MAX_LOGICAL_MESSAGE_BYTES - 259
        && inner[0] == FRAME_TRANSPORT_OPCODE
        && inner[1] == 1
        && inner[3] & ENCODED != 0
        && std::str::from_utf8(id).is_ok()
}

pub struct FrameEncoder(FrameTransportConfig);

impl FrameEncoder {
    pub fn new(config: FrameTransportConfig) -> Self {
        Self(config)
    }
    /// Send the returned frames in order without interleaving other messages.
    pub fn encode(&self, message: LogicalMessage) -> TransportResult<Vec<WireFrame>> {
        let c = &self.0;
        let (kind, raw) = match &message {
            LogicalMessage::Text(s) => (0, s.as_bytes()),
            LogicalMessage::Binary(b) => (1, b.as_slice()),
        };
        if raw.len() > c.max_message_bytes {
            return Err(TooLarge);
        }
        let encoded = (c.compressed()
            && raw.len() >= c.compression_threshold_bytes
            && !(kind == 1 && routes_encoded(raw)))
        .then(|| deflate_raw(raw))
        .filter(|b| b.len() + HEADER < raw.len());
        if encoded.is_none() && (!c.chunking || raw.len() <= c.max_frame_bytes) {
            return Ok(vec![match message {
                LogicalMessage::Text(s) => WireFrame::Text(s),
                LogicalMessage::Binary(b) => WireFrame::Binary(b),
            }]);
        }
        let data = encoded.as_deref().unwrap_or(raw);
        let capacity = if c.chunking {
            c.max_frame_bytes.saturating_sub(HEADER)
        } else {
            data.len()
        };
        if capacity == 0 {
            return Err(InvalidBudget);
        }
        let mut chunks = data.chunks(capacity);
        let mut frames = Vec::with_capacity(chunks.len());
        while let Some(chunk) = chunks.next() {
            let mut flags = if encoded.is_some() { ENCODED } else { 0 };
            if frames.is_empty() {
                flags |= START
            }
            if chunks.len() == 0 {
                flags |= END
            }
            let mut frame = Vec::with_capacity(HEADER + chunk.len());
            frame.extend([FRAME_TRANSPORT_OPCODE, 1, kind, flags]);
            frame.extend_from_slice(chunk);
            frames.push(WireFrame::Binary(frame));
        }
        Ok(frames)
    }
}

struct Assembly {
    kind: u8,
    encoded: bool,
    data: Vec<u8>,
}

pub struct FrameDecoder {
    config: FrameTransportConfig,
    assembly: Option<Assembly>,
}

impl FrameDecoder {
    pub fn new(config: FrameTransportConfig) -> Self {
        Self {
            config,
            assembly: None,
        }
    }
    /// Feed one WebSocket frame. Discard the decoder on a protocol error.
    /// The socket layer limits ordinary frames, as in the upstream synchronous path.
    pub fn push(&mut self, frame: WireFrame) -> TransportResult<Option<LogicalMessage>> {
        // Upstream reserves the first byte alone. There is no escape or fallback
        // for an ordinary binary payload starting with 0x31, even a short one.
        let b = match frame {
            WireFrame::Binary(b) if b.first() == Some(&FRAME_TRANSPORT_OPCODE) => b,
            _ if self.assembly.is_some() => return Err(InvalidSequence),
            WireFrame::Text(s) => return Ok(Some(LogicalMessage::Text(s))),
            WireFrame::Binary(b) => return Ok(Some(LogicalMessage::Binary(b))),
        };
        if b.len() <= HEADER || b[1] != 1 || b[2] > 1 || b[3] & !FLAGS != 0 {
            return Err(InvalidHeader);
        }
        let (kind, flags) = (b[2], b[3]);
        let encoded = flags & ENCODED != 0;
        if encoded && !self.config.compressed() {
            return Err(MissingCodec);
        }
        if flags != FLAGS && !self.config.chunking {
            return Err(ChunkingDisabled);
        }
        if (flags & START != 0) == self.assembly.is_some() {
            return Err(InvalidSequence);
        }
        let limit = self.config.max_message_bytes;
        let mut a = self.assembly.take().unwrap_or(Assembly {
            kind,
            encoded,
            data: Vec::new(),
        });
        if a.kind != kind || a.encoded != encoded {
            return Err(InvalidSequence);
        }
        if b.len() - HEADER > limit - a.data.len() {
            return Err(TooLarge);
        }
        a.data.extend_from_slice(&b[HEADER..]);
        if flags & END == 0 {
            self.assembly = Some(a);
            return Ok(None);
        }
        let data = if encoded {
            inflate_raw(&a.data, limit)?
        } else {
            a.data
        };
        Ok(Some(if kind == 1 {
            LogicalMessage::Binary(data)
        } else {
            let mut s = String::from_utf8(data).map_err(|_| InvalidUtf8)?;
            // TextDecoder strips an initial UTF-8 BOM.
            if s.starts_with('\u{feff}') {
                s.drain(..3);
            }
            LogicalMessage::Text(s)
        }))
    }
}

/// Decode one complete stream, bounding output before every append.
pub fn inflate_raw(input: &[u8], max_output: usize) -> TransportResult<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};

    let mut decoder = Decompress::new(false);
    // miniz_oxide's streaming dictionary is zero-filled. A one-shot decode
    // checks backwards distances against actual output for the first 32 KiB.
    // Beyond that window every legal distance has enough history.
    let mut output = Vec::with_capacity(max_output.min(32 * 1024));
    let mut status = decoder
        .decompress_vec(input, &mut output, FlushDecompress::Finish)
        .map_err(|_| InvalidDeflate)?;
    if status != Status::StreamEnd {
        // Finish cannot resume. Replay to distinguish incomplete input from
        // a full buffer and continue growing as needed.
        output.clear();
        decoder.reset(false);
    }
    while status != Status::StreamEnd {
        let consumed = decoder.total_in() as usize;
        let produced = output.len();
        let remaining = &input[consumed..];
        status = if produced == max_output {
            // The final block may still need to end. Probe without growing the output.
            let status = decoder.decompress(remaining, &mut [0], FlushDecompress::None);
            if decoder.total_out() > max_output as u64 {
                return Err(TooLarge);
            }
            status
        } else {
            if produced == output.capacity() {
                output.reserve_exact(produced.max(8192).min(max_output - produced));
            }
            decoder.decompress_vec(remaining, &mut output, FlushDecompress::None)
        }
        .map_err(|_| InvalidDeflate)?;

        if status != Status::StreamEnd
            && decoder.total_in() == consumed as u64
            && output.len() == produced
        {
            return Err(Truncated);
        }
    }
    if decoder.total_in() < input.len() as u64 {
        return Err(TrailingData);
    }
    Ok(output)
}

/// Encode one raw DEFLATE stream at the same compression level as Node.
pub fn deflate_raw(input: &[u8]) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress, Status};

    let mut encoder = Compress::new(Compression::new(4), false);
    let mut output = Vec::new();
    loop {
        output.reserve(8192);
        let remaining = &input[encoder.total_in() as usize..];
        let status = encoder
            .compress_vec(remaining, &mut output, FlushCompress::Finish)
            .expect("raw DEFLATE compression failed");
        if status == Status::StreamEnd {
            return output;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pattern(n: usize) -> Vec<u8> {
        let mut x = 42u32;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn node_vectors() {
        // Node zlib.deflateRawSync at level 4, except the stored block at level 0.
        assert_eq!(inflate_raw(&[3, 0], 0).unwrap(), b"");
        let text = [
            243, 72, 205, 201, 201, 215, 81, 8, 72, 44, 78, 205, 87, 4, 0,
        ];
        assert_eq!(inflate_raw(&text, 13).unwrap(), b"Hello, Paseo!");
        let json = [
            237, 193, 65, 13, 0, 32, 16, 3, 48, 47, 147, 129, 155, 37, 72, 224, 71, 240, 126, 62,
            72, 219, 155, 221, 211, 172, 20, 0, 0, 0, 248, 83, 222, 0,
        ];
        let expected = format!(r#"{{"data":"{}"}}"#, "a".repeat(4085));
        assert_eq!(inflate_raw(&json, 4096).unwrap(), expected.as_bytes());
        let stored = [1, 6, 0, 249, 255, 115, 116, 111, 114, 101, 100];
        assert_eq!(inflate_raw(&stored, 6).unwrap(), b"stored");
    }

    #[test]
    fn compression_bomb() {
        let data = vec![0; 65536];
        let compressed = deflate_raw(&data);
        assert!(compressed.len() < 256);
        assert_eq!(inflate_raw(&compressed, 32), Err(TooLarge));
        assert_eq!(inflate_raw(&compressed, data.len()).unwrap(), data);
    }

    #[test]
    fn stream_errors() {
        assert_eq!(inflate_raw(&[3], 0), Err(Truncated));
        assert_eq!(inflate_raw(&[7], 100), Err(InvalidDeflate));
        assert_eq!(inflate_raw(&[3, 2, 0], 100), Err(InvalidDeflate));
    }

    #[test]
    fn python_vectors() {
        // zlib.compressobj(level, zlib.DEFLATED, -15), level 6 except stored (0).
        assert_eq!(inflate_raw(&[3, 0], 0).unwrap(), b"");
        assert_eq!(
            inflate_raw(&[0xcb, 0x48, 0xcd, 0xc9, 0xc9, 7, 0], 5).unwrap(),
            b"hello"
        );
        assert_eq!(
            inflate_raw(&[1, 8, 0, 247, 255, 45, 198, 3, 125, 98, 43, 255, 0], 8).unwrap(),
            [45, 198, 3, 125, 98, 43, 255, 0]
        );
        let mut stream = vec![
            0xed, 0xc1, 0x31, 1, 0, 0, 0, 0xc2, 0xa0, 0xac, 0xeb, 0x5f, 0xc2, 0x1a, 0x1e, 0x40, 1,
        ];
        stream.resize(113, 0);
        stream.extend([0xaf, 6]);
        assert_eq!(inflate_raw(&stream, 100000).unwrap(), vec![b'a'; 100000]);
        assert_eq!(inflate_raw(&stream, 99999), Err(TooLarge));
    }

    #[test]
    fn mixed_blocks() {
        // Non-final stored block followed by a fixed block.
        let mut stream = vec![0, 1, 0, 254, 255, b'a'];
        stream.extend(deflate_raw(b"bc"));
        assert_eq!(inflate_raw(&stream, 3).unwrap(), b"abc");
        assert_eq!(inflate_raw(&stream, 2), Err(TooLarge));
    }

    #[test]
    fn invalid_streams() {
        for input in [
            &[][..],
            &[3],
            &[7],
            &[1, 0, 0, 0, 0],
            &[5, 0, 0, 0],
            &[3, 2, 0],
            &[1, 1, 0, 254, 255],
        ] {
            assert!(inflate_raw(input, 100).is_err());
        }
        assert_eq!(inflate_raw(&[3, 0, 0], 0), Err(TrailingData));
        assert_eq!(inflate_raw(&deflate_raw(b"x"), 0), Err(TooLarge));
    }

    #[test]
    fn compression_round_trip() {
        for data in [
            vec![],
            vec![255],
            pattern(1024),
            b"abc123".repeat(50000),
            pattern(100000),
        ] {
            let compressed = deflate_raw(&data);
            assert_eq!(inflate_raw(&compressed, data.len()).unwrap(), data);
        }
    }
    fn config(chunking: bool, codec: bool) -> FrameTransportConfig {
        FrameTransportConfig {
            chunking,
            codec: codec.then(|| FRAME_CODEC_DEFLATE_RAW.to_owned()),
            max_frame_bytes: 64,
            ..FrameTransportConfig::plain()
        }
    }
    fn check(c: FrameTransportConfig, m: LogicalMessage) -> Vec<WireFrame> {
        let frames = FrameEncoder::new(c.clone()).encode(m.clone()).unwrap();
        let mut decoder = FrameDecoder::new(c);
        for (i, f) in frames.iter().enumerate() {
            let got = decoder.push(f.clone()).unwrap();
            assert_eq!(got.as_ref(), (i + 1 == frames.len()).then_some(&m));
        }
        frames
    }

    #[test]
    fn transport_modes() {
        for c in [
            FrameTransportConfig::plain(),
            config(true, false),
            config(false, true),
            config(true, true),
        ] {
            for s in ["🦀a".repeat(2048), "small".into()] {
                check(c.clone(), LogicalMessage::Text(s.clone()));
                check(c.clone(), LogicalMessage::Binary(s.into_bytes()));
            }
            check(c, LogicalMessage::Binary(pattern(2048)));
        }
    }
    fn headers(frames: Vec<WireFrame>, kind: u8, flags: &[u8]) {
        assert_eq!(frames.len(), flags.len());
        for (frame, &flag) in frames.iter().zip(flags) {
            let WireFrame::Binary(b) = frame else {
                panic!()
            };
            assert_eq!(b[..4], [0x31, 1, kind, flag]);
        }
    }

    #[test]
    fn exact_headers() {
        headers(
            check(config(true, false), LogicalMessage::Text("a".repeat(130))),
            0,
            &[1, 0, 2],
        );
        headers(
            check(config(false, true), LogicalMessage::Text("a".repeat(1024))),
            0,
            &[7],
        );
        let data = pattern(128).repeat(10);
        headers(
            check(config(true, true), LogicalMessage::Binary(data)),
            1,
            &[5, 4, 4, 6],
        );
    }

    #[test]
    fn boundaries() {
        let c = config(true, true);
        assert_eq!(
            check(c.clone(), LogicalMessage::Text("a".repeat(64))),
            [WireFrame::Text("a".repeat(64))]
        );
        let raw = pattern(1024);
        assert_eq!(
            check(config(false, true), LogicalMessage::Binary(raw.clone())),
            [WireFrame::Binary(raw)]
        );
        let mut routed = vec![0x30, 0, 1, b'x', 0x31, 1, 0, 7];
        routed.resize(2000, 0);
        assert_eq!(
            check(config(false, true), LogicalMessage::Binary(routed.clone())),
            [WireFrame::Binary(routed)]
        );
        let ids = ["other".into(), "deflate-raw".into()];
        assert_eq!(select_frame_codec(&ids, &ids), Some(ids[1].clone()));
        assert_eq!(select_frame_codec(&ids, &ids[..1]), None);
    }
    fn chunk(kind: u8, flags: u8) -> WireFrame {
        WireFrame::Binary(vec![49, 1, kind, flags, 65])
    }

    #[test]
    fn malformed_envelopes() {
        let mut decoder = FrameDecoder::new(config(true, true));
        for b in [
            vec![49],
            vec![49, 1, 0, 3],
            vec![49, 2, 0, 3, 1],
            vec![49, 1, 2, 3, 1],
            vec![49, 1, 0, 8, 1],
        ] {
            assert_eq!(decoder.push(WireFrame::Binary(b)), Err(InvalidHeader));
        }
        for f in [chunk(0, 0), chunk(0, 2)] {
            assert_eq!(decoder.push(f), Err(InvalidSequence));
        }
        for f in [
            chunk(0, 1),
            chunk(1, 2),
            chunk(0, 6),
            WireFrame::Text("".into()),
            WireFrame::Binary(vec![]),
        ] {
            let mut d = FrameDecoder::new(config(true, true));
            assert_eq!(d.push(chunk(0, 1)), Ok(None));
            assert_eq!(d.push(f), Err(InvalidSequence));
        }
        assert_eq!(
            FrameDecoder::new(config(true, false)).push(chunk(0, 7)),
            Err(MissingCodec)
        );
        for flags in [1, 3, 5] {
            assert_eq!(
                FrameDecoder::new(config(false, true)).push(chunk(0, flags)),
                Err(ChunkingDisabled)
            )
        }
        assert_eq!(
            decoder.push(WireFrame::Binary(vec![49, 1, 0, 3, 255])),
            Err(InvalidUtf8)
        );
        assert!(decoder.push(chunk(0, 7)).is_err());
    }

    #[test]
    fn limits() {
        let mut c = config(true, true);
        c.max_message_bytes = 16;
        assert_eq!(
            FrameEncoder::new(c.clone()).encode(LogicalMessage::Binary(vec![0; 17])),
            Err(TooLarge)
        );
        let mut d = FrameDecoder::new(c);
        let mut f = vec![49, 1, 1, 1];
        f.resize(20, 0);
        assert_eq!(d.push(WireFrame::Binary(f)), Ok(None));
        assert_eq!(d.push(chunk(1, 2)), Err(TooLarge));
        let mut f = vec![49, 1, 1, 7];
        f.extend(deflate_raw(&[0; 17]));
        assert_eq!(d.push(WireFrame::Binary(f)), Err(TooLarge));
    }
}
