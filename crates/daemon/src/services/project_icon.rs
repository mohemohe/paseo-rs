//! Custom icons are validated from their headers without decoding image pixels.

use paseo_core::registry::ProjectRecord;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use paseo_protocol::ProjectIcon;
use sha2::{Digest, Sha256};

use crate::services::upload::base64_encode;

#[path = "project_icon_search.rs"]
mod search;

const MAX_BYTES: usize = 512 * 1024;
const SIZE_ERROR: &str = "Icon must be 512 KB or smaller";
const FORMAT_ERROR: &str = "Unsupported or invalid icon file";
const DIMENSION_ERROR: &str = "Icon must be a square image up to 1024×1024";

fn path(home: &Path, id: &str) -> PathBuf {
    home.join("projects")
        .join("icons")
        .join(format!("{:x}.bin", Sha256::digest(id.as_bytes())))
}

pub(super) fn save(home: &Path, id: &str, data: &str) -> Result<(), String> {
    let bytes = decode(data)?;
    validate(&bytes)?;
    paseo_core::write_file_atomic(&path(home, id), bytes).map_err(|err| err.to_string())
}

pub(super) fn delete(home: &Path, id: &str) -> Result<(), String> {
    match fs::remove_file(path(home, id)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

pub(super) fn resolve(home: &Path, project: &ProjectRecord) -> Option<(&'static str, ProjectIcon)> {
    if project.custom_icon_revision.is_some() {
        return read(home, &project.project_id).map(|icon| ("custom", icon));
    }
    discover(home, Path::new(&project.root_path)).map(|icon| ("automatic", icon))
}

pub(crate) fn revision(source: &str, icon: &ProjectIcon) -> String {
    let hash = Sha256::new()
        .chain_update(&icon.mime_type)
        .chain_update([0])
        .chain_update(&icon.data)
        .finalize();
    format!("{source}:{hash:x}")
}

/// The square image an upload stands for, taken out of an ICO container if it can be.
pub(crate) fn decode_square(data: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = decode(data)?;
    let image = ico_png(&bytes).map(<[u8]>::to_vec).unwrap_or(bytes);
    validate(&image)?;
    Ok(image)
}

/// How a square image goes to clients.
pub(crate) fn payload(image: &[u8]) -> ProjectIcon {
    ProjectIcon {
        mime_type: detect(image).0.to_owned(),
        data: base64_encode(image),
    }
}

pub(crate) fn read_square(path: &Path) -> Option<ProjectIcon> {
    let bytes = bounded_read(path, MAX_BYTES)?;
    validate(&bytes).ok()?;
    Some(payload(&bytes))
}

fn bounded_read(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

fn read(home: &Path, id: &str) -> Option<ProjectIcon> {
    read_square(&path(home, id))
}

// Match Buffer.from(data, "base64"), but stop at the decoded size limit.
fn decode(data: &str) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::with_capacity((data.len() / 4 * 3).min(MAX_BYTES));
    let mut buffer = 0_u16;
    let mut bits = 0;
    for byte in data.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u16::from(value);
        bits += 6;
        if bits >= 8 {
            if bytes.len() == MAX_BYTES {
                return Err(SIZE_ERROR);
            }
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    Ok(bytes)
}

fn validate(bytes: &[u8]) -> Result<&'static str, &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(SIZE_ERROR);
    }
    let (mime, dimensions) = detect(bytes);
    if mime.is_empty() {
        return Err(FORMAT_ERROR);
    }
    match dimensions {
        Some((width, height)) if width == height && (1..=1024).contains(&width) => Ok(mime),
        _ => Err(DIMENSION_ERROR),
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    Some((
        u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?),
        u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?),
    ))
}

fn jpeg_dimensions(mut segment: &[u8]) -> Option<(u32, u32)> {
    while let [0xff, marker, hi, lo, ..] = segment {
        let length = usize::from(u16::from_be_bytes([*hi, *lo]));
        if length < 2 {
            return None;
        }
        // Baseline, extended sequential, and progressive start-of-frame.
        if matches!(marker, 0xc0..=0xc2) {
            let height = u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?);
            let width = u16::from_be_bytes(segment.get(7..9)?.try_into().ok()?);
            return Some((width.into(), height.into()));
        }
        segment = segment.get(2 + length..)?;
    }
    None
}

fn le_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let [a, b, c, d, ..] = bytes else { return None };
    Some((
        u16::from_le_bytes([*a, *b]).into(),
        u16::from_le_bytes([*c, *d]).into(),
    ))
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let header = bytes.get(..30)?;
    match &header[12..16] {
        b"VP8 " => {
            let (width, height) = le_dimensions(&header[26..])?;
            Some((width & 0x3fff, height & 0x3fff))
        }
        b"VP8L" => {
            let bits = u32::from_le_bytes(header[21..25].try_into().ok()?);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        _ => None,
    }
}

fn detect(bytes: &[u8]) -> (&'static str, Option<(u32, u32)>) {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", png_dimensions(bytes))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ("image/jpeg", jpeg_dimensions(&bytes[2..]))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", le_dimensions(&bytes[6..]))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ("image/webp", webp_dimensions(bytes))
    } else if bytes.len() >= 22 && bytes.starts_with(&[0, 0, 1, 0]) && bytes[4..6] != [0, 0] {
        // Like upstream, trust ICO containers with at least one directory entry.
        ("image/x-icon", Some((1, 1)))
    } else {
        ("", None)
    }
}

pub(super) fn discover(home: &Path, root: &Path) -> Option<ProjectIcon> {
    let candidate = search::find(home, root)?;
    let bytes = bounded_read(&candidate.target, 32 * 1024)?;
    let data = ico_png(&bytes).unwrap_or(&bytes);
    let mime = match detect(data) {
        ("", _) if candidate.extension == "svg" => "image/svg+xml",
        ("", _) if candidate.extension == "ico" => "image/x-icon",
        (mime, Some((w, h))) if w == h => mime,
        _ => return None,
    };
    Some(ProjectIcon {
        mime_type: mime.to_owned(),
        data: base64_encode(data),
    })
}

// Native clients can render PNG frames even when they cannot decode ICO.
fn ico_png(bytes: &[u8]) -> Option<&[u8]> {
    let [0, 0, 1, 0, lo, hi, entries @ ..] = bytes else {
        return None;
    };
    entries
        .as_chunks::<16>()
        .0
        .iter()
        .take(u16::from_le_bytes([*lo, *hi]) as usize)
        .filter_map(|entry| {
            let size = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
            let frame = bytes.get(offset..offset.checked_add(size)?)?;
            let width = if entry[0] == 0 {
                256
            } else {
                u16::from(entry[0])
            };
            frame
                .starts_with(b"\x89PNG\r\n\x1a\n")
                .then_some((width, frame))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, frame)| frame)
}
