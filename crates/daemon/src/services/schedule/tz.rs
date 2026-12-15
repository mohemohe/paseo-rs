//! TZif transition times and UTC offsets, in minutes for the cron evaluator.
use std::{fs, path::Path};

#[derive(Default)]
pub(super) struct Zone {
    initial: i64,
    transitions: Vec<(i64, i64)>,
}

impl Zone {
    pub(super) fn load(name: Option<&str>) -> Result<Self, String> {
        let Some(name) = name.filter(|name| *name != "UTC") else {
            return Ok(Self::default());
        };
        let invalid = || format!("Invalid timezone: {name}");
        if name.starts_with('/') || name.contains("..") || name.contains('\\') || name.contains(':')
        {
            return Err(invalid());
        }
        let bytes = fs::read(Path::new("/usr/share/zoneinfo").join(name)).map_err(|_| invalid())?;
        Self::parse(&bytes).ok_or_else(invalid)
    }

    // A v2+ file starts with a 32-bit compatibility block. Use its counts
    // to skip directly to the following 64-bit block.
    fn parse(data: &[u8]) -> Option<Self> {
        let (mut header, mut body) = Header::read(data)?;
        let width = if header.version == 0 {
            4
        } else {
            (header, body) = Header::read(body.get(header.size32()..)?)?;
            8
        };
        let (times, rest) = body.split_at_checked(header.changes * width)?;
        let (indices, rest) = rest.split_at_checked(header.changes)?;
        let types = rest.get(..header.types * 6)?;
        let offset = |index: u8| -> Option<i64> {
            let pos = usize::from(index) * 6;
            let seconds = i32::from_be_bytes(types.get(pos..pos + 4)?.try_into().ok()?);
            Some(i64::from(seconds).div_euclid(60))
        };
        let mut transitions = Vec::with_capacity(indices.len());
        for (bytes, &index) in times.chunks_exact(width).zip(indices) {
            let seconds = if width == 4 {
                i64::from(i32::from_be_bytes(bytes.try_into().ok()?))
            } else {
                i64::from_be_bytes(bytes.try_into().ok()?)
            };
            // First whole UTC minute at or after this transition.
            let minute = seconds.div_euclid(60) + i64::from(seconds.rem_euclid(60) != 0);
            transitions.push((minute, offset(index)?));
        }
        Some(Self {
            initial: offset(0)?,
            transitions,
        })
    }

    // The final offset remains in force indefinitely.
    pub(super) fn segment(&self, minute: i64) -> (i64, i64) {
        let i = self.transitions.partition_point(|&(at, _)| at <= minute);
        let offset = self.transitions[..i].last().map_or(self.initial, |t| t.1);
        (offset, self.transitions.get(i).map_or(i64::MAX, |t| t.0))
    }
}

struct Header {
    version: u8,
    changes: usize,
    types: usize,
    other_bytes: usize,
}

impl Header {
    fn read(data: &[u8]) -> Option<(Self, &[u8])> {
        let (header, body) = data.split_at_checked(44)?;
        if &header[..4] != b"TZif" || !matches!(header[4], 0 | b'2'..=b'4') {
            return None;
        }
        let mut counts = header[20..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| u32::from_be_bytes(chunk) as usize);
        let utc = counts.next()?;
        let standard = counts.next()?;
        let leaps = counts.next()?;
        let changes = counts.next()?;
        let types = counts.next()?;
        let abbreviations = counts.next()?;
        Some((
            Self {
                version: header[4],
                changes,
                types,
                other_bytes: utc + standard + leaps * 8 + abbreviations,
            },
            body,
        ))
    }

    fn size32(&self) -> usize {
        self.changes * 5 + self.types * 6 + self.other_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_transitions_and_invalid_files() {
        let mut data = [0; 44];
        data[..4].copy_from_slice(b"TZif");
        data[35] = 1;
        data[39] = 2;
        let mut bytes = data.to_vec();
        bytes.extend(60i32.to_be_bytes());
        bytes.push(1);
        for seconds in [3600i32, -3600] {
            bytes.extend(seconds.to_be_bytes());
            bytes.extend([0, 0]);
        }
        let zone = Zone::parse(&bytes).unwrap();
        assert_eq!(zone.segment(0), (60, 1));
        assert_eq!(zone.segment(1), (-60, i64::MAX));
        assert!(Zone::parse(&bytes[..50]).is_none());
        bytes[48] = 2;
        assert!(Zone::parse(&bytes).is_none());
    }
}
