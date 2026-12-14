//! File uploads (`file.upload.request` plus file-transfer binary frames) and uploaded images.
//!
//! Upstream: `packages/server/src/server/file-upload/index.ts` (v0.20.3) `FileUploadStore`,
//! `readUploadedImageFile`, `writeUploadedImage` and `sanitizeFileName`, and
//! `packages/server/src/server/agent/prompt-attachments.ts` `resolveAgentPrompt` (without
//! upstream's `preprocessImages` resizing). Uploads live in `<PASEO_HOME>/uploads/<id>/<name>`
//! with ids `upload_<uuid>`; each connection owns its pending uploads, keyed by request id.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use paseo_protocol::{
    AgentAttachment, FileTransferFrame, FileUploadRequestPayload, FileUploadResponsePayload,
    ImageAttachment, RequiredNullable, UploadedFileAttachment, UploadedFileRole, UploadedFileType,
    UploadedImage,
};

/// Upstream `MAX_UPLOADED_IMAGE_BYTES`: the largest uploaded image a prompt reads back.
pub(crate) const MAX_UPLOADED_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
/// The largest file a client may upload, as the desktop's own limit. Upstream takes uploads
/// of any size (its 50 MiB cap applies only to reading an uploaded image back).
pub(crate) const MAX_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;
/// Upstream `FileUploadStore.defaultStaleUploadTimeoutMs`.
const STALE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Most file systems cap a single file name at 255 bytes.
const MAX_FILE_NAME_BYTES: usize = 255;

const OUTSIDE_UPLOADS: &str = "Uploaded image path is outside the uploads directory.";

pub(crate) fn uploads_root(paseo_home: &Path) -> PathBuf {
    paseo_home.join("uploads")
}

fn new_upload_id() -> String {
    format!("upload_{}", uuid::Uuid::new_v4())
}

struct PendingUpload {
    request_id: String,
    id: String,
    file_name: String,
    mime_type: String,
    size: u64,
    path: PathBuf,
    received: u64,
    file: Option<fs::File>,
    last_activity: Instant,
}

/// One connection's uploads in flight (upstream keys `FileUploadStore.pending` by source).
/// Frames are applied in arrival order by the connection's read loop.
pub(crate) struct ConnectionUploads {
    paseo_home: PathBuf,
    pending: HashMap<String, PendingUpload>,
}

impl ConnectionUploads {
    pub(crate) fn new(paseo_home: PathBuf) -> Self {
        Self {
            paseo_home,
            pending: HashMap::new(),
        }
    }

    /// Upstream `beginUpload`: a repeated request id cancels the earlier upload.
    pub(crate) async fn begin(&mut self, request: &FileUploadRequestPayload) {
        self.prune_stale().await;
        if let Some(existing) = self.pending.remove(&request.request_id) {
            remove_upload_directory(&self.paseo_home, existing).await;
        }
        let file_name = sanitize_file_name(request.file_name.as_str());
        let id = new_upload_id();
        let path = uploads_root(&self.paseo_home).join(&id).join(&file_name);
        self.pending.insert(
            request.request_id.clone(),
            PendingUpload {
                request_id: request.request_id.clone(),
                id,
                file_name,
                mime_type: request.mime_type.as_str().to_owned(),
                size: request.size,
                path,
                received: 0,
                file: None,
                last_activity: Instant::now(),
            },
        );
    }

    /// Upstream `receiveFrame`: applies one frame and returns the `file.upload.response` once
    /// the upload completes or fails. Frames for unknown request ids are ignored.
    pub(crate) async fn receive_frame(
        &mut self,
        frame: FileTransferFrame,
    ) -> Option<FileUploadResponsePayload> {
        self.prune_stale().await;
        let mut upload = self.pending.remove(frame.request_id())?;
        upload.last_activity = Instant::now();
        let is_end = matches!(frame, FileTransferFrame::End { .. });
        let (upload, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = apply_frame(&mut upload, frame);
            (upload, outcome)
        })
        .await
        .ok()?;
        match outcome {
            Ok(()) if is_end => {
                if upload.received != upload.size {
                    let error = format!(
                        "Upload size mismatch: expected {}, received {}.",
                        upload.size, upload.received
                    );
                    let response = failed_response(&upload, error);
                    remove_upload_directory(&self.paseo_home, upload).await;
                    return Some(response);
                }
                Some(completed_response(upload))
            }
            Ok(()) => {
                self.pending.insert(upload.request_id.clone(), upload);
                None
            }
            Err(error) => {
                let response = failed_response(&upload, error);
                remove_upload_directory(&self.paseo_home, upload).await;
                Some(response)
            }
        }
    }

    /// Cancels every unfinished upload, as upstream does when the connection's operations end.
    pub(crate) async fn cancel_all(&mut self) {
        for (_, upload) in self.pending.drain() {
            remove_upload_directory(&self.paseo_home, upload).await;
        }
    }

    /// When the longest-idle unfinished upload goes stale (upstream's per-upload
    /// `createStaleUploadTimeout`); `None` without unfinished uploads.
    pub(crate) fn next_stale_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending
            .values()
            .map(|upload| upload.last_activity + STALE_UPLOAD_TIMEOUT)
            .min()
            .map(tokio::time::Instant::from_std)
    }

    /// Removes uploads idle for [`STALE_UPLOAD_TIMEOUT`], with their partial files.
    pub(crate) async fn prune_stale(&mut self) {
        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, upload)| upload.last_activity.elapsed() >= STALE_UPLOAD_TIMEOUT)
            .map(|(request_id, _)| request_id.clone())
            .collect();
        for request_id in stale {
            if let Some(upload) = self.pending.remove(&request_id) {
                remove_upload_directory(&self.paseo_home, upload).await;
            }
        }
    }
}

fn apply_frame(upload: &mut PendingUpload, frame: FileTransferFrame) -> Result<(), String> {
    match frame {
        FileTransferFrame::Begin { .. } => {
            if upload.size > MAX_UPLOAD_BYTES {
                return Err(format!(
                    "Upload is too large: {} bytes, at most {MAX_UPLOAD_BYTES} are accepted.",
                    upload.size
                ));
            }
            let directory = upload
                .path
                .parent()
                .expect("upload paths have an upload directory");
            fs::create_dir_all(directory).map_err(|error| error.to_string())?;
            let file = fs::File::create(&upload.path).map_err(|error| error.to_string())?;
            upload.file = Some(file);
            Ok(())
        }
        FileTransferFrame::Chunk { payload, .. } => {
            let Some(file) = upload.file.as_mut() else {
                return Err("Upload chunks arrived before file begin.".to_owned());
            };
            let next = upload.received + payload.len() as u64;
            if next > upload.size {
                return Err(format!(
                    "Upload exceeded declared size: expected {}, received {next}.",
                    upload.size
                ));
            }
            file.write_all(&payload)
                .map_err(|error| error.to_string())?;
            upload.received = next;
            Ok(())
        }
        FileTransferFrame::End { .. } => {
            // Upstream completes an upload whose begin never arrived only when nothing was
            // declared; any declared bytes fail the size check.
            if let Some(file) = upload.file.take() {
                file.sync_all().map_err(|error| error.to_string())?;
            }
            Ok(())
        }
    }
}

fn completed_response(upload: PendingUpload) -> FileUploadResponsePayload {
    FileUploadResponsePayload {
        request_id: upload.request_id,
        file: RequiredNullable::value(UploadedFileAttachment {
            kind: UploadedFileType,
            id: upload.id,
            file_name: upload.file_name,
            mime_type: upload.mime_type,
            size: upload.size,
            path: upload.path.to_string_lossy().into_owned(),
            role: None,
        }),
        error: RequiredNullable::null(),
    }
}

fn failed_response(upload: &PendingUpload, error: String) -> FileUploadResponsePayload {
    FileUploadResponsePayload {
        request_id: upload.request_id.clone(),
        file: RequiredNullable::null(),
        error: RequiredNullable::value(error),
    }
}

async fn remove_upload_directory(paseo_home: &Path, upload: PendingUpload) {
    let directory = uploads_root(paseo_home).join(&upload.id);
    drop(upload);
    let _ = tokio::task::spawn_blocking(move || match fs::remove_dir_all(&directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    })
    .await;
}

/// Upstream `sanitizeFileName`: keeps the client's file name, replacing only what cannot
/// appear in a single file name on Linux, macOS or Windows.
pub(crate) fn sanitize_file_name(value: &str) -> String {
    // Node's posix `basename` ignores trailing separators ("report.pdf/" is "report.pdf").
    let trimmed = value.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let replaced: String = base
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
            {
                '_'
            } else {
                character
            }
        })
        .collect();
    let name = replaced.trim();
    if name.is_empty() || name == "." || name == ".." {
        return "upload".to_owned();
    }
    fit_file_name_length(name)
}

/// Node `path.extname` of a base name: from the last `.` that is not the first character.
fn extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(index) if index > 0 => &name[index..],
        _ => "",
    }
}

fn fit_file_name_length(name: &str) -> String {
    if name.len() <= MAX_FILE_NAME_BYTES {
        return name.to_owned();
    }
    let extension = extension(name);
    let kept_extension = if extension.len() < MAX_FILE_NAME_BYTES {
        extension
    } else {
        ""
    };
    let stem_source = &name[..name.len() - kept_extension.len()];
    let mut stem = String::new();
    for character in stem_source.chars() {
        if stem.len() + character.len_utf8() + kept_extension.len() > MAX_FILE_NAME_BYTES {
            break;
        }
        stem.push(character);
    }
    stem + kept_extension
}

/// Upstream `readUploadedImageFile`: reads an uploaded image after proving its canonical path
/// is strictly inside `<PASEO_HOME>/uploads` and that it is a bounded regular file.
fn read_uploaded_image_file(
    paseo_home: &Path,
    file_name: &str,
    path: &str,
) -> Result<(Vec<u8>, PathBuf), String> {
    let uploads = fs::canonicalize(uploads_root(paseo_home)).map_err(|_| OUTSIDE_UPLOADS)?;
    let candidate = path.trim();
    if candidate.is_empty() {
        return Err(OUTSIDE_UPLOADS.to_owned());
    }
    let resolved = match fs::canonicalize(candidate) {
        Ok(resolved) => resolved,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(format!("Uploaded image not found: {file_name}"));
        }
        Err(error) => return Err(error.to_string()),
    };
    match resolved.strip_prefix(&uploads) {
        Ok(relative) if !relative.as_os_str().is_empty() => {}
        _ => return Err(OUTSIDE_UPLOADS.to_owned()),
    }
    // The canonical path has no symbolic links left; a link swapped in since is refused.
    let metadata = fs::symlink_metadata(&resolved).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("Uploaded image path is not a regular file.".to_owned());
    }
    if metadata.len() > MAX_UPLOADED_IMAGE_BYTES {
        return Err(format!(
            "Uploaded image exceeds the {MAX_UPLOADED_IMAGE_BYTES} byte limit ({} bytes).",
            metadata.len()
        ));
    }
    let bytes = fs::read(&resolved).map_err(|error| error.to_string())?;
    Ok((bytes, resolved))
}

/// Upstream `sniffRasterMimeType`: the image type the bytes start with.
fn sniff_raster_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// A prompt's images after its uploaded ones were read back.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ResolvedImages {
    /// The inline images, then the uploaded ones.
    pub(crate) images: Vec<ImageAttachment>,
    /// The attachments left to render as text.
    pub(crate) attachments: Vec<AgentAttachment>,
    /// The uploaded images as read: the type their bytes start with, their size on disk and
    /// their canonical path (upstream `uploadedImages`).
    pub(crate) uploaded: Vec<UploadedImage>,
}

/// A prompt's images and the attachments left to render as text, after uploaded images
/// (`uploaded_file` with `role: "image"`) were read back from disk (upstream
/// `resolveAgentPrompt`, without its image resizing).
pub(crate) fn resolve_uploaded_images(
    paseo_home: &Path,
    images: &[ImageAttachment],
    attachments: &[AgentAttachment],
) -> Result<ResolvedImages, String> {
    let mut resolved = ResolvedImages {
        images: images.to_vec(),
        ..ResolvedImages::default()
    };
    for attachment in attachments {
        match attachment {
            AgentAttachment::UploadedFile {
                id,
                file_name,
                mime_type,
                path,
                role: Some(UploadedFileRole::Image),
                ..
            } => {
                let (bytes, resolved_path) = read_uploaded_image_file(paseo_home, file_name, path)?;
                let mime_type = sniff_raster_mime_type(&bytes)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| mime_type.clone());
                resolved.uploaded.push(UploadedImage {
                    id: id.clone(),
                    file_name: file_name.clone(),
                    mime_type: mime_type.clone(),
                    size: bytes.len() as u64,
                    path: resolved_path.to_string_lossy().into_owned(),
                });
                resolved.images.push(ImageAttachment {
                    data: base64_encode(&bytes),
                    mime_type,
                });
            }
            other => resolved.attachments.push(other.clone()),
        }
    }
    Ok(resolved)
}

/// Upstream `writeUploadedImage`: stores an inline image under `uploads/upload_<uuid>/image.<subtype>`
/// so a queued message can name the file instead of carrying its bytes.
pub(crate) fn write_uploaded_image(
    paseo_home: &Path,
    image: &ImageAttachment,
) -> Result<AgentAttachment, String> {
    let bytes = base64_decode_lenient(&image.data);
    let id = new_upload_id();
    let subtype: String = image
        .mime_type
        .split('/')
        .nth(1)
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let subtype = if subtype.is_empty() {
        "bin".to_owned()
    } else {
        subtype
    };
    let file_name = format!("image.{subtype}");
    let directory = uploads_root(paseo_home).join(&id);
    let path = directory.join(&file_name);
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    fs::write(&path, &bytes).map_err(|error| error.to_string())?;
    Ok(AgentAttachment::UploadedFile {
        id,
        file_name,
        mime_type: image.mime_type.clone(),
        size: bytes.len() as u64,
        path: path.to_string_lossy().into_owned(),
        role: Some(UploadedFileRole::Image),
    })
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let value = (b0 << 16) | (b1 << 8) | b2;
        output.push(BASE64_ALPHABET[((value >> 18) & 0x3f) as usize] as char);
        output.push(BASE64_ALPHABET[((value >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            output.push(BASE64_ALPHABET[((value >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(BASE64_ALPHABET[(value & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

/// Node's `Buffer.from(data, "base64")`: accepts both alphabets, skips anything else and
/// stops at padding.
fn base64_decode_lenient(text: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0_u32;
    let mut bits = 0_u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_sanitized_like_upstream() {
        assert_eq!(sanitize_file_name("photo.png"), "photo.png");
        assert_eq!(sanitize_file_name("dir/sub/photo.png"), "photo.png");
        assert_eq!(sanitize_file_name("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_file_name("back\\slash"), "back_slash");
        assert_eq!(sanitize_file_name("tab\there"), "tab_here");
        assert_eq!(sanitize_file_name("  .  "), "upload");
        assert_eq!(sanitize_file_name(".."), "upload");
        // Node's `basename` drops trailing separators.
        assert_eq!(sanitize_file_name("dir/"), "dir");
        assert_eq!(sanitize_file_name("report.pdf//"), "report.pdf");
        assert_eq!(sanitize_file_name("/"), "upload");
        let long = format!("{}.png", "a".repeat(300));
        let fitted = sanitize_file_name(&long);
        assert_eq!(fitted.len(), 255);
        assert!(fitted.ends_with(".png"));
        let multibyte = format!("{}.txt", "あ".repeat(100));
        let fitted = sanitize_file_name(&multibyte);
        assert!(fitted.len() <= 255 && fitted.ends_with(".txt"));
    }

    #[test]
    fn base64_round_trips_and_decodes_leniently() {
        for input in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            assert_eq!(base64_decode_lenient(&base64_encode(input)), input);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_decode_lenient("Zm9v\nYmE="), b"fooba");
        assert_eq!(base64_decode_lenient("-_8"), base64_decode_lenient("+/8"));
    }

    #[test]
    fn raster_types_are_sniffed() {
        assert_eq!(
            sniff_raster_mime_type(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0]),
            Some("image/png")
        );
        assert_eq!(
            sniff_raster_mime_type(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_raster_mime_type(b"GIF89a.."), Some("image/gif"));
        assert_eq!(
            sniff_raster_mime_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_raster_mime_type(b"hello"), None);
    }

    #[test]
    fn uploaded_images_must_live_inside_the_uploads_directory() {
        let home = tempfile::tempdir().unwrap();
        let outside = home.path().join("outside.png");
        fs::write(&outside, b"\x89PNG\r\n\x1a\n").unwrap();
        let error =
            read_uploaded_image_file(home.path(), "outside.png", &outside.to_string_lossy())
                .unwrap_err();
        assert_eq!(error, OUTSIDE_UPLOADS);

        let directory = uploads_root(home.path()).join("upload_x");
        fs::create_dir_all(&directory).unwrap();
        let inside = directory.join("a.png");
        fs::write(&inside, b"\x89PNG\r\n\x1a\nrest").unwrap();
        let (bytes, _) =
            read_uploaded_image_file(home.path(), "a.png", &inside.to_string_lossy()).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");

        let missing = directory.join("missing.png");
        assert_eq!(
            read_uploaded_image_file(home.path(), "missing.png", &missing.to_string_lossy())
                .unwrap_err(),
            "Uploaded image not found: missing.png"
        );
        assert_eq!(
            read_uploaded_image_file(home.path(), "dir", &directory.to_string_lossy()).unwrap_err(),
            "Uploaded image path is not a regular file."
        );
        #[cfg(unix)]
        {
            let link = directory.join("link.png");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert_eq!(
                read_uploaded_image_file(home.path(), "link.png", &link.to_string_lossy())
                    .unwrap_err(),
                OUTSIDE_UPLOADS
            );
        }
    }

    #[tokio::test]
    async fn uploads_store_frames_and_report_size_errors() {
        let home = tempfile::tempdir().unwrap();
        let mut uploads = ConnectionUploads::new(home.path().to_path_buf());
        let request = |request_id: &str, size: u64| FileUploadRequestPayload {
            file_name: paseo_protocol::NonEmptyString::new("notes.txt").unwrap(),
            mime_type: paseo_protocol::NonEmptyString::new("text/plain").unwrap(),
            size,
            modified_at: "2026-12-13T00:00:00.000Z".to_owned(),
            request_id: request_id.to_owned(),
        };
        let begin = |request_id: &str| FileTransferFrame::Begin {
            request_id: request_id.to_owned(),
            metadata: paseo_protocol::FileBeginMetadata {
                mime: "text/plain".to_owned(),
                size: 5,
                encoding: paseo_protocol::FileTransferEncoding::Binary,
                modified_at: "x".to_owned(),
                revision: None,
                file_name: None,
            },
        };
        let chunk = |request_id: &str, bytes: &[u8]| FileTransferFrame::Chunk {
            request_id: request_id.to_owned(),
            payload: bytes.to_vec(),
        };
        let end = |request_id: &str| FileTransferFrame::End {
            request_id: request_id.to_owned(),
        };

        uploads.begin(&request("ok", 5)).await;
        assert_eq!(uploads.receive_frame(begin("ok")).await, None);
        assert_eq!(uploads.receive_frame(chunk("ok", b"hel")).await, None);
        assert_eq!(uploads.receive_frame(chunk("ok", b"lo")).await, None);
        let response = uploads.receive_frame(end("ok")).await.unwrap();
        let file = response.file.into_option().unwrap();
        assert_eq!(response.error, RequiredNullable::null());
        assert!(file.id.starts_with("upload_"));
        assert_eq!(file.file_name, "notes.txt");
        assert_eq!(file.size, 5);
        assert_eq!(fs::read(&file.path).unwrap(), b"hello");
        assert_eq!(
            PathBuf::from(&file.path),
            uploads_root(home.path()).join(&file.id).join("notes.txt")
        );

        uploads.begin(&request("over", 2)).await;
        uploads.receive_frame(begin("over")).await;
        let response = uploads.receive_frame(chunk("over", b"abc")).await.unwrap();
        assert_eq!(
            response.error.into_option().as_deref(),
            Some("Upload exceeded declared size: expected 2, received 3.")
        );
        // The failed upload is gone: later frames are ignored.
        assert_eq!(uploads.receive_frame(end("over")).await, None);

        uploads.begin(&request("short", 4)).await;
        uploads.receive_frame(begin("short")).await;
        uploads.receive_frame(chunk("short", b"ab")).await;
        let response = uploads.receive_frame(end("short")).await.unwrap();
        assert_eq!(
            response.error.into_option().as_deref(),
            Some("Upload size mismatch: expected 4, received 2.")
        );

        uploads.begin(&request("early", 4)).await;
        let response = uploads.receive_frame(chunk("early", b"ab")).await.unwrap();
        assert_eq!(
            response.error.into_option().as_deref(),
            Some("Upload chunks arrived before file begin.")
        );

        uploads.begin(&request("huge", MAX_UPLOAD_BYTES + 1)).await;
        let response = uploads.receive_frame(begin("huge")).await.unwrap();
        assert_eq!(
            response.error.into_option().as_deref(),
            Some("Upload is too large: 52428801 bytes, at most 52428800 are accepted.")
        );
        assert_eq!(uploads.receive_frame(end("huge")).await, None);

        // Only the completed upload's directory is left.
        let left: Vec<_> = fs::read_dir(uploads_root(home.path()))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].to_string_lossy(), file.id);
    }
}
