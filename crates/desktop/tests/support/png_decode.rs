// RFC 1950 zlib framing and RFC 1951 DEFLATE, bounded by the PNG scanline size.
fn inflate(data: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("truncated zlib stream".into());
    }
    let header = u16::from_be_bytes([data[0], data[1]]);
    if data[0] & 15 != 8 || data[0] >> 4 > 7 || data[1] & 32 != 0 || !header.is_multiple_of(31) {
        return Err("invalid or unsupported zlib header".into());
    }
    let mut bits = Bits {
        data: &data[2..],
        pos: 0,
    };
    let mut out = Vec::new();
    out.try_reserve_exact(expected)
        .map_err(|_| "image too large")?;
    loop {
        let last = bits.read(1)?;
        match bits.read(2)? {
            0 => {
                bits.pos = bits.pos.next_multiple_of(8);
                let len = bits.read(16)?;
                if len ^ bits.read(16)? != 0xffff || len > expected - out.len() {
                    return Err("invalid stored block length".into());
                }
                let start = bits.pos / 8;
                bits.advance(len * 8)?;
                out.extend_from_slice(&bits.data[start..start + len]);
            }
            kind @ (1 | 2) => {
                let (literal, distance) = if kind == 1 {
                    let mut lengths = [8; 288];
                    lengths[144..256].fill(9);
                    lengths[256..280].fill(7);
                    (Huffman::new(&lengths)?, Huffman::new(&[5; 32])?)
                } else {
                    dynamic_tables(&mut bits)?
                };
                loop {
                    match literal.decode(&mut bits)? {
                        256 => break,
                        byte @ 0..=255 if out.len() < expected => out.push(byte as u8),
                        code @ 257..=285 => {
                            const LENGTH: [usize; 29] = [
                                3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43,
                                51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
                            ];
                            let index = code - 257;
                            let extra = if code == 285 {
                                0
                            } else {
                                (index / 4).saturating_sub(1)
                            };
                            let mut len = LENGTH[index] + bits.read(extra)?;
                            let dist = match distance.decode(&mut bits)? {
                                d @ 0..=3 => d + 1,
                                d @ 4..=29 => {
                                    let n = d / 2 - 1;
                                    1 + ((2 + d % 2) << n) + bits.read(n)?
                                }
                                _ => return Err("reserved distance code".into()),
                            };
                            if dist > out.len() || len > expected - out.len() {
                                return Err("invalid DEFLATE back-reference".into());
                            }
                            // Overlapping matches can reuse the bytes just copied.
                            let start = out.len() - dist;
                            while len > 0 {
                                let count = len.min(out.len() - start);
                                out.extend_from_within(start..start + count);
                                len -= count;
                            }
                        }
                        _ => return Err("invalid literal or excessive output".into()),
                    }
                }
            }
            _ => return Err("reserved DEFLATE block type".into()),
        }
        if last != 0 {
            break;
        }
    }
    if bits.pos.div_ceil(8) != bits.data.len() - 4 || out.len() != expected {
        return Err("unexpected DEFLATE stream or image length".into());
    }
    let (mut a, mut b) = (1u32, 0u32);
    // 5552 is the maximum safe number of bytes between reductions for u32.
    for chunk in out.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    if ((b << 16) | a).to_be_bytes() != data[data.len() - 4..] {
        return Err("zlib Adler-32 mismatch".into());
    }
    Ok(out)
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    // The four Adler bytes pad lookahead at the end. Never consume them.
    fn peek(&self) -> usize {
        let bytes = self.data[self.pos / 8..].first_chunk::<4>().unwrap();
        (u32::from_le_bytes(*bytes) >> (self.pos % 8)) as usize
    }

    fn advance(&mut self, n: usize) -> Result<(), String> {
        self.pos += n;
        if self.pos > (self.data.len() - 4) * 8 {
            return Err("truncated DEFLATE block".into());
        }
        Ok(())
    }

    fn read(&mut self, n: usize) -> Result<usize, String> {
        let value = self.peek() & ((1 << n) - 1);
        self.advance(n)?;
        Ok(value)
    }
}

struct Huffman(Vec<(u16, u8)>);

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self, String> {
        let max = lengths.iter().copied().max().unwrap_or(0);
        let mut table = vec![(0, 0); 1 << max];
        let mut code = 0usize;
        for width in 1..=max {
            code <<= 1;
            for (symbol, &len) in lengths.iter().enumerate() {
                if len != width {
                    continue;
                }
                if code >= 1 << width {
                    return Err("oversubscribed Huffman tree".into());
                }
                // Canonical codes arrive MSB first in a byte stream read LSB first.
                let key = code.reverse_bits() >> (usize::BITS - u32::from(width));
                for slot in table[key..].iter_mut().step_by(1 << width) {
                    *slot = (symbol as u16, width);
                }
                code += 1;
            }
        }
        Ok(Self(table))
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize, String> {
        let (symbol, width) = self.0[bits.peek() & (self.0.len() - 1)];
        if width == 0 {
            return Err("invalid Huffman code".into());
        }
        bits.advance(width as usize)?;
        Ok(symbol as usize)
    }
}

fn dynamic_tables(bits: &mut Bits<'_>) -> Result<(Huffman, Huffman), String> {
    let literals = 257 + bits.read(5)?;
    let distances = 1 + bits.read(5)?;
    let count = 4 + bits.read(4)?;
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut codes = [0; 19];
    for &index in &ORDER[..count] {
        codes[index] = bits.read(3)? as u8;
    }
    let tree = Huffman::new(&codes)?;
    let total = literals + distances;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let (len, repeat) = match tree.decode(bits)? {
            16 => (
                *lengths.last().ok_or("missing previous code length")?,
                3 + bits.read(2)?,
            ),
            17 => (0, 3 + bits.read(3)?),
            18 => (0, 11 + bits.read(7)?),
            len => (len as u8, 1),
        };
        lengths.resize(lengths.len() + repeat, len);
    }
    if literals > 286 || lengths.len() != total || lengths[256] == 0 {
        return Err("invalid dynamic Huffman lengths".into());
    }
    Ok((
        Huffman::new(&lengths[..literals])?,
        Huffman::new(&lengths[literals..])?,
    ))
}

fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut j = 0;
            while j < 8 {
                c = (c >> 1) ^ if c & 1 != 0 { 0xedb88320 } else { 0 };
                j += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut crc = !0u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ TABLE[(crc as u8 ^ byte) as usize];
    }
    !crc
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

/// Decode non-interlaced 8-bit RGB or RGBA snapshots.
pub fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut rest = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n")
        .ok_or("invalid PNG signature")?;
    let mut header = None;
    let mut compressed = Vec::new();
    let mut ended_data = false;
    loop {
        if rest.len() < 12 {
            return Err("truncated PNG chunk".into());
        }
        let len = word(rest) as usize;
        let (chunk, tail) = rest
            .split_at_checked(12 + len)
            .ok_or("truncated PNG data")?;
        rest = tail;
        let kind = &chunk[4..8];
        let data = &chunk[8..8 + len];
        if crc32(&chunk[4..8 + len]) != word(&chunk[8 + len..]) {
            return Err(format!("bad CRC for {}", String::from_utf8_lossy(kind)));
        }
        if header.is_none() && kind != b"IHDR" {
            return Err("missing PNG header".into());
        }
        match kind {
            b"IHDR" => {
                if header.is_some() || len != 13 {
                    return Err("invalid IHDR".into());
                }
                let (w, h) = (word(data), word(&data[4..]));
                if w == 0 || h == 0 || data[8] != 8 || data[10..] != [0, 0, 0] {
                    return Err("expected non-interlaced 8-bit PNG with valid dimensions and standard compression and filters".into());
                }
                let channels = match data[9] {
                    2 => 3,
                    6 => 4,
                    _ => return Err("expected RGB or RGBA PNG".into()),
                };
                header = Some((w, h, channels));
            }
            b"IDAT" if !ended_data => compressed.extend_from_slice(data),
            b"IEND" if len == 0 && rest.is_empty() => break,
            b"PLTE" if compressed.is_empty() => (),
            b"tRNS" => return Err("PNG transparency key unsupported".into()),
            _ if kind[0].is_ascii_lowercase() => ended_data |= !compressed.is_empty(),
            _ => {
                return Err(format!(
                    "unsupported or misplaced PNG chunk {}",
                    String::from_utf8_lossy(kind)
                ));
            }
        }
    }
    let (w, h, channels) = header.ok_or("missing IHDR")?;
    let stride = w as usize * channels;
    let size = (stride + 1)
        .checked_mul(h as usize)
        .ok_or("image too large")?;
    let mut raw = inflate(&compressed, size)?;
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    let zero = vec![0; stride];
    let mut above = zero.as_slice();
    for scanline in raw.chunks_exact_mut(stride + 1) {
        let (filter, row) = scanline.split_first_mut().unwrap();
        match *filter {
            0 => (),
            1 => {
                for i in channels..stride {
                    row[i] = row[i].wrapping_add(row[i - channels]);
                }
            }
            2 => {
                for (x, y) in row.iter_mut().zip(above) {
                    *x = x.wrapping_add(*y);
                }
            }
            3 | 4 => {
                for i in 0..stride {
                    let (left, corner) = if i < channels {
                        (0, 0)
                    } else {
                        (row[i - channels], above[i - channels])
                    };
                    let up = above[i];
                    let prediction = if *filter == 3 {
                        (left & up) + ((left ^ up) >> 1)
                    } else {
                        paeth(left, up, corner)
                    };
                    row[i] = row[i].wrapping_add(prediction);
                }
            }
            _ => return Err(format!("invalid PNG filter {filter}")),
        }
        if channels == 4 {
            rgba.extend_from_slice(row);
        } else {
            for &[r, g, b] in row.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        above = row;
    }
    Ok((w, h, rgba))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (da, db, dc) = (
        (p - a as i16).abs(),
        (p - b as i16).abs(),
        (p - c as i16).abs(),
    );
    if da <= db && da <= dc {
        a
    } else if db <= dc {
        b
    } else {
        c
    }
}

#[test]
fn stored_and_fixed_blocks_check_adler32() {
    let stored = [
        120, 1, 1, 9, 0, 246, 255, 97, 98, 99, 97, 98, 99, 97, 98, 99, 17, 61, 3, 115,
    ];
    let mut fixed = [120, 156, 75, 76, 74, 78, 4, 35, 0, 17, 61, 3, 115];
    for stream in [stored.as_slice(), fixed.as_slice()] {
        assert_eq!(inflate(stream, 9).unwrap(), b"abcabcabc");
    }
    fixed[12] ^= 1;
    assert!(inflate(&fixed, 9).unwrap_err().contains("Adler"));
}
