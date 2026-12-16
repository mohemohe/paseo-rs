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

// RFC 1951 section 3.2.5. Both directions use the same base/extra-bit tables.
const LENGTH: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const DIST: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
fn length_bits(i: usize) -> usize {
    if i == 28 {
        0
    } else {
        (i / 4).saturating_sub(1)
    }
}
fn distance_bits(i: usize) -> usize {
    (i / 2).saturating_sub(1)
}

struct Bits<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> TransportResult<usize> {
        let mut value = 0;
        for shift in 0..n {
            let byte = *self.bytes.get(self.bit / 8).ok_or(Truncated)?;
            value |= usize::from((byte >> (self.bit % 8)) & 1) << shift;
            self.bit += 1;
        }
        Ok(value)
    }
}

// Canonical codes of each width are consecutive, in symbol order.
struct Huffman {
    counts: [usize; 16],
    symbols: Vec<usize>,
}

impl Huffman {
    fn new(widths: &[usize], code_lengths: bool) -> TransportResult<Self> {
        let mut counts = [0; 16];
        for &w in widths {
            if w != 0 {
                counts[w] += 1;
            }
        }
        let mut free = 1usize;
        let mut symbols = Vec::with_capacity(widths.len());
        for (w, &count) in counts.iter().enumerate().skip(1) {
            free = (free * 2).checked_sub(count).ok_or(InvalidDeflate)?;
            if count > 0 {
                symbols.extend(
                    widths
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &v)| (w == v).then_some(i)),
                )
            }
        }
        // Only literal/distance alphabets allow a lone one-bit code.
        // An empty distance alphabet is valid until a match needs it.
        if free != 0 && (code_lengths || symbols.len() != counts[1]) {
            return Err(InvalidDeflate);
        }
        Ok(Self { counts, symbols })
    }
    fn symbol(&self, bits: &mut Bits<'_>) -> TransportResult<usize> {
        let (mut offset, mut code) = (0, 0);
        for &count in &self.counts[1..] {
            code = code * 2 + bits.read(1)?;
            if code < count {
                return Ok(self.symbols[offset + code]);
            }
            code -= count;
            offset += count;
        }
        Err(InvalidDeflate)
    }
}
fn fixed() -> TransportResult<(Huffman, Huffman)> {
    let mut widths = [8; 288];
    widths[144..256].fill(9);
    widths[256..280].fill(7);
    Ok((
        Huffman::new(&widths, false)?,
        Huffman::new(&[5; 32], false)?,
    ))
}
fn dynamic(bits: &mut Bits<'_>) -> TransportResult<(Huffman, Huffman)> {
    let literals = bits.read(5)? + 257;
    let distances = bits.read(5)? + 1;
    if literals > 286 || distances > 30 {
        return Err(InvalidDeflate);
    }
    let order = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut codes = [0; 19];
    for &i in &order[..bits.read(4)? + 4] {
        codes[i] = bits.read(3)?
    }
    let tree = Huffman::new(&codes, true)?;
    let total = literals + distances;
    let mut widths = Vec::with_capacity(total);
    while widths.len() < total {
        let (value, n) = match tree.symbol(bits)? {
            16 => (*widths.last().ok_or(InvalidDeflate)?, bits.read(2)? + 3),
            17 => (0, bits.read(3)? + 3),
            18 => (0, bits.read(7)? + 11),
            w => (w, 1),
        };
        if widths.len() + n > total {
            return Err(InvalidDeflate);
        }
        widths.resize(widths.len() + n, value);
    }
    if widths[256] == 0 {
        return Err(InvalidDeflate);
    }
    Ok((
        Huffman::new(&widths[..literals], false)?,
        Huffman::new(&widths[literals..], false)?,
    ))
}

/// Decode one complete stream, bounding output before every append.
pub fn inflate_raw(input: &[u8], max_output: usize) -> TransportResult<Vec<u8>> {
    let mut bits = Bits {
        bytes: input,
        bit: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = bits.read(1)? != 0;
        let (lit, dist) = match bits.read(2)? {
            0 => {
                bits.bit = bits.bit.next_multiple_of(8);
                let n = bits.read(16)?;
                if bits.read(16)? != n ^ 0xffff {
                    return Err(InvalidDeflate);
                }
                if n > max_output - out.len() {
                    return Err(TooLarge);
                }
                let start = bits.bit / 8;
                out.extend_from_slice(input.get(start..start + n).ok_or(Truncated)?);
                bits.bit += n * 8;
                if last {
                    break;
                }
                continue;
            }
            1 => fixed()?,
            2 => dynamic(&mut bits)?,
            _ => return Err(InvalidDeflate),
        };
        loop {
            match lit.symbol(&mut bits)? {
                v @ 0..=255 => {
                    if out.len() == max_output {
                        return Err(TooLarge);
                    }
                    out.push(v as u8);
                }
                256 => break,
                v @ 257..=285 => {
                    let i = v - 257;
                    let n = LENGTH[i] + bits.read(length_bits(i))?;
                    let d = dist.symbol(&mut bits)?;
                    let back = DIST.get(d).ok_or(InvalidDeflate)? + bits.read(distance_bits(d))?;
                    if back > out.len() {
                        return Err(InvalidDeflate);
                    }
                    if n > max_output - out.len() {
                        return Err(TooLarge);
                    }
                    // Matches may overlap their own output.
                    for _ in 0..n {
                        out.push(out[out.len() - back]);
                    }
                }
                _ => return Err(InvalidDeflate),
            }
        }
        if last {
            break;
        }
    }
    if bits.bit.div_ceil(8) != input.len() {
        return Err(TrailingData);
    }
    Ok(out)
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    pending: usize,
    used: usize,
}

impl Writer {
    fn put(&mut self, value: usize, width: usize) {
        self.pending |= value << self.used;
        self.used += width;
        while self.used >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.used -= 8;
        }
    }
    // Huffman codes alone are transmitted most significant bit first.
    fn code(&mut self, value: usize, width: usize) {
        self.put(
            value.reverse_bits() >> (usize::BITS as usize - width),
            width,
        )
    }
    fn fixed(&mut self, symbol: usize) {
        match symbol {
            0..=143 => self.code(48 + symbol, 8),
            144..=255 => self.code(400 + symbol - 144, 9),
            256..=279 => self.code(symbol - 256, 7),
            _ => self.code(192 + symbol - 280, 8),
        }
    }
    fn emit_match(&mut self, n: usize, back: usize) {
        let i = LENGTH.partition_point(|&base| base <= n) - 1;
        self.fixed(257 + i);
        self.put(n - LENGTH[i], length_bits(i));
        let d = DIST.partition_point(|&base| base <= back) - 1;
        self.code(d, 5);
        self.put(back - DIST[d], distance_bits(d));
    }
}

/// Emit one final fixed-Huffman block with a 32 KiB LZ77 window.
pub fn deflate_raw(input: &[u8]) -> Vec<u8> {
    const WINDOW: usize = 32768;
    let mut writer = Writer::default();
    writer.put(3, 3); // final, fixed Huffman
    let mut heads = vec![usize::MAX; WINDOW];
    let mut prev = vec![usize::MAX; WINDOW];
    let mut pos = 0;
    while pos < input.len() {
        let mut best = 2;
        let mut distance = 0;
        let limit = (input.len() - pos).min(258);
        if limit >= 3 {
            let hash = ((input[pos] as usize * 251 + input[pos + 1] as usize) * 251
                + input[pos + 2] as usize)
                % WINDOW;
            let previous = heads[hash];
            let mut candidate = previous;
            heads[hash] = pos;
            // Bound chain traversal even for collision-heavy inputs.
            for _ in 0..64 {
                if candidate == usize::MAX || pos - candidate > WINDOW {
                    break;
                }
                let mut n = 0;
                while n < limit && input[pos + n] == input[candidate + n] {
                    n += 1;
                }
                if n > best {
                    best = n;
                    distance = pos - candidate;
                    if best == limit {
                        break;
                    }
                }
                candidate = prev[candidate % WINDOW];
            }
            // Update after searching so a distance of exactly WINDOW stays usable.
            prev[pos % WINDOW] = previous;
        }
        if distance == 0 {
            writer.fixed(input[pos] as usize);
            pos += 1;
        } else {
            writer.emit_match(best, distance);
            pos += best;
        }
    }
    writer.fixed(256);
    if writer.used != 0 {
        writer.bytes.push(writer.pending as u8);
    }
    writer.bytes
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
            &[5, 4, 6],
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
