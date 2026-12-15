//! Inline subset of upstream WorkspaceFilesSession.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use paseo_protocol::{FileExplorerFile, FileExplorerRequest, FileExplorerResponsePayload};

use super::upload::{MAX_UPLOADED_IMAGE_BYTES, base64_encode};
use crate::router::iso8601_utc_from_unix_ms;

const OUTSIDE: &str = "Access outside of workspace is not allowed";
const TOO_LARGE: &str = "File is too large to display";

pub(crate) async fn handle(
    home: PathBuf,
    request: FileExplorerRequest,
) -> FileExplorerResponsePayload {
    let mut response = FileExplorerResponsePayload {
        cwd: request.cwd.trim().to_owned(),
        path: request.path.unwrap_or_else(|| ".".into()),
        mode: request.mode,
        request_id: request.request_id,
        directory: None,
        file: None,
        error: None,
    };
    if response.cwd.is_empty() {
        response.cwd = request.cwd;
        response.error = Some("cwd is required".into());
    } else if response.mode != "file" {
        response.error = Some("この操作には対応していません。".into());
    } else {
        let cwd = response.cwd.clone();
        let path = response.path.clone();
        let limit = request
            .max_bytes
            .unwrap_or(u64::MAX)
            .min(MAX_UPLOADED_IMAGE_BYTES);
        match tokio::task::spawn_blocking(move || read_file(&home, &cwd, &path, limit)).await {
            Ok(Ok(file)) => {
                response.path.clone_from(&file.path);
                response.file = Some(file);
            }
            Ok(Err(error)) => response.error = Some(error.to_string()),
            Err(_) => response.error = Some("ファイルを読み込めませんでした。".into()),
        }
    }
    response
}

// Normalize before resolving symlinks, as Node's path.resolve does.
fn resolve(base: &Path, input: &str) -> io::Result<PathBuf> {
    let input = Path::new(input.trim());
    let path = if let Ok(rest) = input.strip_prefix("~") {
        std::env::home_dir()
            .ok_or_else(|| io::Error::other(OUTSIDE))?
            .join(rest)
    } else {
        base.join(input)
    };
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(component),
        }
    }
    Ok(result)
}

/// Both paths must be canonical.
pub(super) fn readable_path(home: &Path, target: &Path) -> bool {
    // Only user content is readable inside daemon state, even with cwd="/".
    let Ok(state) = target.strip_prefix(home) else {
        return true;
    };
    [
        "uploads",
        "paseo-attachments",
        "desktop-attachments",
        "plans",
        "worktrees",
    ]
    .iter()
    .any(|dir| state.starts_with(dir))
}

fn read_file(home: &Path, cwd: &str, path: &str, limit: u64) -> io::Result<FileExplorerFile> {
    let root = resolve(&std::env::current_dir()?, cwd)?;
    let requested = resolve(&root, path)?;
    let relative = requested
        .strip_prefix(&root)
        .map_err(|_| io::Error::other(OUTSIDE))?;
    let target = requested.canonicalize()?;
    if !target.starts_with(root.canonicalize()?) {
        return Err(io::Error::other(OUTSIDE));
    }
    if !readable_path(&home.canonicalize()?, &target) {
        return Err(io::Error::other(
            "Access to Paseo daemon state is not allowed",
        ));
    }
    let before = fs::symlink_metadata(&target)?;
    if !before.is_file() {
        return Err(io::Error::other("Requested path is not a file"));
    }
    let file = File::open(&target)?;
    let meta = file.metadata()?;
    #[cfg(unix)]
    let revision = {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (meta.dev(), meta.ino()) {
            return Err(io::Error::other(OUTSIDE));
        }
        let ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        Some(format!("{}:{}:{}:{ns}", meta.dev(), meta.ino(), meta.len()))
    };
    #[cfg(not(unix))]
    let revision = None;
    if meta.len() > limit {
        return Err(io::Error::other(TOO_LARGE));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(TOO_LARGE));
    }
    let modified = meta.modified()?.duration_since(UNIX_EPOCH).map_or_else(
        |e| -(e.duration().as_millis() as i64),
        |d| d.as_millis() as i64,
    );
    let ext = target
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let size = bytes.len() as u64;
    let (kind, encoding, mime, content) = classify(&ext, bytes);
    Ok(FileExplorerFile {
        path: relative
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/"),
        kind: kind.into(),
        encoding: encoding.into(),
        mime_type: Some(mime.into()),
        content,
        size,
        modified_at: iso8601_utc_from_unix_ms(modified),
        revision,
    })
}

fn classify(
    ext: &str,
    bytes: Vec<u8>,
) -> (&'static str, &'static str, &'static str, Option<String>) {
    let mime = match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "woff2" => "font/woff2",
        _ => {
            let controls = bytes
                .iter()
                .filter(|&&b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
                .count();
            if controls * 10 <= bytes.len() * 3
                && !bytes.contains(&0)
                && let Ok(text) = String::from_utf8(bytes)
            {
                let mime = if ext == "json" {
                    "application/json"
                } else {
                    "text/plain"
                };
                return ("text", "utf-8", mime, Some(text));
            }
            return ("binary", "none", "application/octet-stream", None);
        }
    };
    if mime.starts_with("image/") {
        ("image", "base64", mime, Some(base64_encode(&bytes)))
    } else {
        ("binary", "none", mime, None)
    }
}
