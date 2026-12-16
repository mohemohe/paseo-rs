//! Explorer subset of upstream WorkspaceFilesSession.
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use paseo_protocol::{
    FileExplorerDirectory, FileExplorerEntry, FileExplorerEntryKind, FileExplorerFile,
    FileExplorerRequest, FileExplorerResponsePayload, FileVersion, FileVersionKind,
};

use super::upload::base64_encode;
use crate::router::{OutboundSender, iso8601_utc_from_unix_ms};
use paseo_protocol::{
    FileBeginMetadata, FileTransferEncoding, encode_file_begin, encode_file_chunk, encode_file_end,
};

const OUTSIDE: &str = "Access outside of workspace is not allowed";
const TOO_LARGE: &str = "File is too large to display";

pub(crate) async fn handle(
    home: PathBuf,
    request: FileExplorerRequest,
    outbound: OutboundSender,
) -> Option<FileExplorerResponsePayload> {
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
    } else if response.mode == "list" {
        let cwd = response.cwd.clone();
        let path = response.path.clone();
        match tokio::task::spawn_blocking(move || list(&home, &cwd, &path)).await {
            Ok(Ok(directory)) => {
                response.path.clone_from(&directory.path);
                response.directory = Some(directory);
            }
            Ok(Err(error)) => response.error = Some(error.to_string()),
            Err(error) => response.error = Some(error.to_string()),
        }
    } else if response.mode != "file" {
        response.error = Some("この操作には対応していません。".into());
    } else if request.accept_binary == Some(true) {
        let cwd = response.cwd.clone();
        let path = response.path.clone();
        let id = response.request_id.clone();
        match tokio::task::spawn_blocking(move || {
            stream_file(&home, &cwd, &path, request.max_bytes, &id, outbound)
        })
        .await
        {
            Ok(Ok(())) => return None,
            Ok(Err(error)) => response.error = Some(error.to_string()),
            Err(error) => response.error = Some(error.to_string()),
        }
    } else {
        let cwd = response.cwd.clone();
        let path = response.path.clone();
        let limit = inline_read_limit(request.max_bytes);
        match tokio::task::spawn_blocking(move || read_file(&home, &cwd, &path, limit)).await {
            Ok(Ok(file)) => {
                response.path.clone_from(&file.path);
                response.file = Some(file);
            }
            Ok(Err(error)) => response.error = Some(error.to_string()),
            Err(_) => response.error = Some("ファイルを読み込めませんでした。".into()),
        }
    }
    Some(response)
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

pub(super) struct Workspace {
    pub root: PathBuf,
    pub real: PathBuf,
    pub home: PathBuf,
}

impl Workspace {
    pub fn new(home: &Path, cwd: &str) -> io::Result<Self> {
        let root = workspace_root(cwd)?;
        Ok(Self {
            real: root.canonicalize()?,
            root,
            home: home.canonicalize()?,
        })
    }

    pub fn requested(&self, path: &str) -> io::Result<PathBuf> {
        let requested = resolve(&self.root, path)?;
        let relative = requested
            .strip_prefix(&self.root)
            .map_err(|_| io::Error::other(OUTSIDE))?;
        self.check(&self.real.join(relative))?;
        Ok(requested)
    }

    pub fn relative(&self, path: &Path) -> io::Result<String> {
        relative(&self.root, path)
    }

    pub fn check(&self, path: &Path) -> io::Result<()> {
        if !path.starts_with(&self.real) {
            return Err(io::Error::other(OUTSIDE));
        }
        if !readable_path(&self.home, path) {
            return Err(io::Error::other(
                "Access to Paseo daemon state is not allowed",
            ));
        }
        Ok(())
    }

    pub fn target(&self, path: &Path) -> io::Result<PathBuf> {
        let target = path.canonicalize()?;
        self.check(&target)?;
        Ok(target)
    }
}

fn workspace_root(cwd: &str) -> io::Result<PathBuf> {
    if cwd.trim().is_empty() {
        return Err(io::Error::other("cwd is required"));
    }
    resolve(&std::env::current_dir()?, cwd)
}

fn relative(root: &Path, path: &Path) -> io::Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| io::Error::other(OUTSIDE))?;
    if rel.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(rel
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn list(home: &Path, cwd: &str, path: &str) -> io::Result<FileExplorerDirectory> {
    let ws = Workspace::new(home, cwd)?;
    let requested = ws.requested(path)?;
    let target = ws.target(&requested)?;
    if !fs::metadata(&target)?.is_dir() {
        return Err(io::Error::other("Requested path is not a directory"));
    }
    let mut entries = Vec::new();
    for child in fs::read_dir(target)? {
        let name = child?.file_name();
        let path = requested.join(&name);
        let Ok(meta) = ws.target(&path).and_then(fs::metadata) else {
            continue;
        };
        entries.push(FileExplorerEntry {
            name: name.to_string_lossy().into_owned(),
            path: ws.relative(&path)?,
            kind: if meta.is_dir() {
                FileExplorerEntryKind::Directory
            } else {
                FileExplorerEntryKind::File
            },
            size: meta.len(),
            modified_at: modified_at(&meta)?,
        });
    }
    entries.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| super::collation::compare_names(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(FileExplorerDirectory {
        path: ws.relative(&requested)?,
        entries,
    })
}

pub(super) fn open_regular(target: &Path) -> io::Result<(File, fs::Metadata)> {
    let before = fs::symlink_metadata(target)?;
    if !before.is_file() {
        return Err(io::Error::other("Requested path is not a file"));
    }
    let file = File::open(target)?;
    let meta = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (meta.dev(), meta.ino()) {
            return Err(io::Error::other(OUTSIDE));
        }
    }
    Ok((file, meta))
}

pub(super) fn revision(meta: &fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        Some(format!("{}:{}:{}:{ns}", meta.dev(), meta.ino(), meta.len()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

pub(super) fn modified_at(meta: &fs::Metadata) -> io::Result<String> {
    let modified = meta.modified()?.duration_since(UNIX_EPOCH).map_or_else(
        |e| -(e.duration().as_millis() as i64),
        |d| d.as_millis() as i64,
    );
    Ok(iso8601_utc_from_unix_ms(modified))
}

fn extension(target: &Path) -> String {
    target
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The session must guard daemon state before calling this workspace-scoped probe.
pub(crate) fn file_version(cwd: &str, path: &str) -> FileVersion {
    let probe = || -> io::Result<FileVersion> {
        let root = workspace_root(cwd)?;
        let requested = resolve(&root, path)?;
        let path = relative(&root, &requested)?;
        let target = requested.canonicalize()?;
        if !target.starts_with(root.canonicalize()?) {
            return Err(io::Error::other(OUTSIDE));
        }
        let (file, meta) = open_regular(&target)?;
        let mut sample = Vec::new();
        file.take(8192).read_to_end(&mut sample)?;
        // A sniff sample can end mid-character. Complete reads stay strict.
        if let Err(err) = std::str::from_utf8(&sample)
            && err.error_len().is_none()
        {
            sample.truncate(err.valid_up_to());
        }
        let (kind, _, mime, _) = classify(&extension(&target), sample);
        Ok(FileVersion::Ready {
            cwd: root.to_string_lossy().into_owned(),
            path,
            size: meta.len(),
            modified_at: modified_at(&meta)?,
            revision: revision(&meta),
            kind: Some(match kind {
                "text" => FileVersionKind::Text,
                "image" => FileVersionKind::Image,
                _ => FileVersionKind::Binary,
            }),
            mime_type: Some(mime.into()),
        })
    };
    match probe() {
        Ok(version) => version,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            FileVersion::Missing {
                cwd: cwd.into(),
                path: path.into(),
            }
        }
        Err(e) => FileVersion::Error {
            cwd: cwd.into(),
            path: path.into(),
            error: e.to_string(),
        },
    }
}

fn inline_read_limit(max_bytes: Option<u64>) -> u64 {
    max_bytes.filter(|&limit| limit != 0).unwrap_or(u64::MAX)
}

fn read_file(home: &Path, cwd: &str, path: &str, limit: u64) -> io::Result<FileExplorerFile> {
    let ws = Workspace::new(home, cwd)?;
    let requested = ws.requested(path)?;
    let target = ws.target(&requested)?;
    let (file, meta) = open_regular(&target)?;
    let revision = revision(&meta);
    if meta.len() > limit {
        return Err(io::Error::other(TOO_LARGE));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(TOO_LARGE));
    }
    let ext = extension(&target);
    let size = bytes.len() as u64;
    let (kind, encoding, mime, content) = classify(&ext, bytes);
    Ok(FileExplorerFile {
        path: ws.relative(&requested)?,
        kind: kind.into(),
        encoding: encoding.into(),
        mime_type: Some(mime.into()),
        content,
        size,
        modified_at: modified_at(&meta)?,
        revision,
    })
}

pub(super) fn looks_binary(bytes: &[u8]) -> bool {
    let controls = bytes
        .iter()
        .filter(|&&b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
        .count();
    controls * 10 > bytes.len() * 3 || bytes.contains(&0)
}

fn classify(
    ext: &str,
    bytes: Vec<u8>,
) -> (&'static str, &'static str, &'static str, Option<String>) {
    let Some(mime) = binary_mime(ext) else {
        if !looks_binary(&bytes)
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
    };
    if mime.starts_with("image/") {
        ("image", "base64", mime, Some(base64_encode(&bytes)))
    } else {
        ("binary", "none", mime, None)
    }
}

fn binary_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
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
        _ => return None,
    })
}

const STREAM_CHUNK: usize = 256 * 1024;
const CHANGED: &str = "File changed during transfer";

fn read_block(file: &mut File, buf: &mut [u8], remaining: &mut u64) -> io::Result<usize> {
    let count = (*remaining).min(STREAM_CHUNK as u64) as usize;
    let n = file.read(&mut buf[..count])?;
    if n == 0 {
        return Err(io::Error::other(CHANGED));
    }
    *remaining -= n as u64;
    Ok(n)
}

// Carry up to three bytes of a partial UTF-8 character into the next block.
fn stream_is_binary(file: &mut File, size: u64, buf: &mut [u8]) -> io::Result<bool> {
    let mut remaining = size;
    let mut controls = 0u64;
    let mut carry = 0;
    while remaining > 0 {
        let n = read_block(file, &mut buf[carry..], &mut remaining)?;
        let block = &buf[carry..carry + n];
        if block.contains(&0) {
            return Ok(true);
        }
        controls += block
            .iter()
            .filter(|&&b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
            .count() as u64;
        let end = carry + n;
        carry = match std::str::from_utf8(&buf[..end]) {
            Ok(_) => 0,
            Err(e) if e.error_len().is_none() => {
                buf.copy_within(e.valid_up_to()..end, 0);
                end - e.valid_up_to()
            }
            Err(_) => return Ok(true),
        };
    }
    Ok(carry != 0 || controls * 10 > size * 3)
}

fn stream_file(
    home: &Path,
    cwd: &str,
    path: &str,
    limit: Option<u64>,
    id: &str,
    outbound: OutboundSender,
) -> io::Result<()> {
    let ws = Workspace::new(home, cwd)?;
    let target = ws.target(&ws.requested(path)?)?;
    let (mut file, meta) = open_regular(&target)?;
    let size = meta.len();
    if limit.is_some_and(|max| size > max) {
        return Err(io::Error::other(TOO_LARGE));
    }
    let ext = extension(&target);
    let mut buf = vec![0; STREAM_CHUNK + 3];
    let (mime, encoding) = match binary_mime(&ext) {
        Some(mime) => (mime, FileTransferEncoding::Binary),
        None if stream_is_binary(&mut file, size, &mut buf)? => {
            ("application/octet-stream", FileTransferEncoding::Binary)
        }
        None => (
            if ext == "json" {
                "application/json"
            } else {
                "text/plain"
            },
            FileTransferEncoding::Utf8,
        ),
    };
    file.rewind()?;
    let metadata = FileBeginMetadata {
        mime: mime.into(),
        size,
        encoding,
        modified_at: modified_at(&meta)?,
        revision: revision(&meta),
        file_name: None,
    };
    // Wait for queue capacity before reading another block on this worker.
    let runtime = tokio::runtime::Handle::current();
    let send = |frame: Result<Vec<u8>, paseo_protocol::FileTransferEncodeError>| {
        if runtime.block_on(outbound.send_binary(frame.map_err(io::Error::other)?)) {
            Ok(())
        } else {
            Err(io::Error::other("File transfer interrupted"))
        }
    };
    send(encode_file_begin(id, &metadata))?;
    let mut remaining = size;
    while remaining > 0 {
        let n = read_block(&mut file, &mut buf, &mut remaining)?;
        send(encode_file_chunk(id, &buf[..n]))?;
    }
    let after = file.metadata()?;
    if after.len() != size
        || revision(&after) != metadata.revision
        || after.modified()? != meta.modified()?
    {
        return Err(io::Error::other(CHANGED));
    }
    send(encode_file_end(id))
}

#[cfg(test)]
mod tests {
    use super::inline_read_limit;

    #[test]
    fn inline_reads_follow_the_requested_limit() {
        let requested = 51 * 1024 * 1024;
        assert_eq!(inline_read_limit(Some(requested)), requested);
        assert_eq!(inline_read_limit(None), u64::MAX);
        assert_eq!(inline_read_limit(Some(0)), u64::MAX);
    }
}
