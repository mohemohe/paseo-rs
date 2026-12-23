//! Workspace entry mutations and optimistic file writes.
use super::file_explorer::{Workspace, file_version, modified_at, open_regular, revision};
use crate::{router::SessionContext, services::DaemonServices};
use paseo_protocol::{
    self as wire, FileContentEncoding, FileExplorerEntryKind, FileWriteResult,
    FsFileWriteRequestPayload, SessionOutboundMessage,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

async fn entry(
    services: &DaemonServices,
    cwd: &str,
    op: impl FnOnce(Workspace) -> io::Result<String> + Send + 'static,
) -> Result<String, String> {
    let home = services.paseo_home.clone();
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || Workspace::new(&home, &cwd).and_then(op))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub(crate) async fn create(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: wire::FsEntryCreateRequestPayload,
) {
    let path = request.parent_path.clone();
    let name = request.name;
    let result = entry(services, &request.cwd, move |ws| {
        create_entry(&ws, &path, &name, request.kind)
    })
    .await;
    ctx.send_session(SessionOutboundMessage::FsEntryCreateResponse {
        payload: Box::new(wire::FsEntryCreateResponsePayload {
            request_id: request.request_id,
            cwd: request.cwd,
            parent_path: request.parent_path,
            success: result.is_ok(),
            error: result.as_ref().err().cloned().into(),
            path: result.ok().into(),
        }),
    })
    .await;
}

pub(crate) async fn rename(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: wire::FsEntryRenameRequestPayload,
) {
    let path = request.path.clone();
    let name = request.name;
    let result = entry(services, &request.cwd, move |ws| {
        rename_entry(&ws, &path, &name)
    })
    .await;
    ctx.send_session(SessionOutboundMessage::FsEntryRenameResponse {
        payload: Box::new(wire::FsEntryRenameResponsePayload {
            request_id: request.request_id,
            cwd: request.cwd,
            path: request.path,
            success: result.is_ok(),
            error: result.as_ref().err().cloned().into(),
            renamed_path: result.ok().into(),
        }),
    })
    .await;
}

pub(crate) async fn duplicate(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: wire::FsEntryDuplicateRequestPayload,
) {
    let path = request.path.clone();
    let result = entry(services, &request.cwd, move |ws| {
        duplicate_entry(&ws, &path)
    })
    .await;
    ctx.send_session(SessionOutboundMessage::FsEntryDuplicateResponse {
        payload: Box::new(wire::FsEntryDuplicateResponsePayload {
            request_id: request.request_id,
            cwd: request.cwd,
            path: request.path,
            success: result.is_ok(),
            error: result.as_ref().err().cloned().into(),
            duplicated_path: result.ok().into(),
        }),
    })
    .await;
}

pub(crate) async fn delete(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: wire::FsEntryDeleteRequestPayload,
) {
    let path = request.path.clone();
    let result = entry(services, &request.cwd, move |ws| delete_entry(&ws, &path)).await;
    ctx.send_session(SessionOutboundMessage::FsEntryDeleteResponse {
        payload: Box::new(wire::FsEntryDeleteResponsePayload {
            request_id: request.request_id,
            cwd: request.cwd,
            path: request.path,
            success: result.is_ok(),
            error: result.as_ref().err().cloned().into(),
        }),
    })
    .await;
}

fn valid_name(name: &str) -> io::Result<&str> {
    match name.trim() {
        "" | "." | ".." => Err(io::Error::other("Invalid name")),
        n if n.contains(['/', '\\']) => {
            Err(io::Error::other("Name cannot contain path separators"))
        }
        n => Ok(n),
    }
}

fn exists(name: &str) -> io::Error {
    io::Error::other(format!("\"{name}\" already exists"))
}

fn missing(error: io::Error) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) {
        io::Error::other("File or folder no longer exists")
    } else {
        error
    }
}

// Resolve the parent independently so a link cannot disguise an outside entry.
fn source(ws: &Workspace, path: &str, op: &str) -> io::Result<PathBuf> {
    let src = ws.requested(path)?;
    let target = match ws.target(&src) {
        Ok(target) => target,
        // A dangling link still has a directory entry to rename, copy or unlink.
        Err(e) if e.kind() == io::ErrorKind::NotFound && src.is_symlink() => src.clone(),
        Err(e) => return Err(missing(e)),
    };
    if target == ws.real || src == ws.root {
        return Err(io::Error::other(format!("Cannot {op} the workspace root")));
    }
    let actual = src
        .parent()
        .unwrap()
        .canonicalize()?
        .join(src.file_name().unwrap());
    ws.check(&actual)?;
    if ws.home.starts_with(&actual) {
        return Err(io::Error::other(
            "Access to Paseo daemon state is not allowed",
        ));
    }
    Ok(src)
}

fn create_entry(
    ws: &Workspace,
    path: &str,
    name: &str,
    kind: FileExplorerEntryKind,
) -> io::Result<String> {
    let name = valid_name(name)?;
    let parent = ws.requested(path)?;
    let real = ws.target(&parent)?;
    if !real.is_dir() {
        return Err(io::Error::other("Parent path is not a directory"));
    }
    let dest = real.join(name);
    ws.check(&dest)?;
    match kind {
        FileExplorerEntryKind::Directory => fs::create_dir(dest),
        FileExplorerEntryKind::File => {
            let mut opts = OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o644);
            }
            opts.write(true).create_new(true).open(dest).map(drop)
        }
    }
    .map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            exists(name)
        } else {
            e
        }
    })?;
    ws.relative(&parent.join(name))
}

fn delete_entry(ws: &Workspace, path: &str) -> io::Result<String> {
    let src = source(ws, path, "delete")?;
    if fs::symlink_metadata(&src)?.is_dir() {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
    .map_err(missing)?;
    Ok(String::new())
}

fn same_entry(a: &Path, b: &Path) -> io::Result<bool> {
    if a.to_string_lossy().to_lowercase() != b.to_string_lossy().to_lowercase() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let a = fs::symlink_metadata(a)?;
        let b = fs::symlink_metadata(b)?;
        Ok(a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(!a.is_symlink() && !b.is_symlink() && a.canonicalize()? == b.canonicalize()?)
    }
}

fn git_move(root: &Path, from: &str, to: &str) -> io::Result<bool> {
    let run = |args: &[&str]| {
        let mut command = Command::new("git");
        paseo_core::bounded_command::configure_background_command(&mut command);
        command
            .current_dir(root)
            .env_remove("GIT_LITERAL_PATHSPECS")
            .args(args);
        paseo_core::bounded_command::stop_git_discovery(&mut command);
        command.output()
    };
    let probe = match run(&["rev-parse", "--is-inside-work-tree"]) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    if !probe.status.success() || !probe.stdout.starts_with(b"true") {
        return Ok(false);
    }
    let checked = |args: &[&str]| {
        let out = run(args)?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(out.stdout)
    };
    if checked(&["ls-files", "-z", "--", &format!(":(literal){from}")])?.is_empty() {
        return Ok(false);
    }
    checked(&["mv", "--", from, to])?;
    Ok(true)
}

fn rename_entry(ws: &Workspace, path: &str, name: &str) -> io::Result<String> {
    let name = valid_name(name)?;
    let src = source(ws, path, "rename")?;
    let dest = src.with_file_name(name);
    ws.check(&src.parent().unwrap().canonicalize()?.join(name))?;
    let to = ws.relative(&dest)?;
    if src == dest {
        return Ok(to);
    }
    match fs::symlink_metadata(&dest) {
        Ok(_) if !same_entry(&src, &dest)? => return Err(exists(name)),
        Ok(_) => {
            ws.target(&dest)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if !git_move(&ws.real, &ws.relative(&src)?, &to)? {
        fs::rename(src, dest).map_err(missing)?
    }
    Ok(to)
}

fn duplicate_entry(ws: &Workspace, path: &str) -> io::Result<String> {
    let src = source(ws, path, "duplicate")?;
    let name = src.file_name().unwrap().to_string_lossy();
    let split = if fs::symlink_metadata(&src)?.is_dir() {
        name.len()
    } else {
        name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len())
    };
    let (stem, ext) = name.split_at(split);
    let parent = src.parent().unwrap().canonicalize()?;
    let mut n = 1;
    loop {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!(" {n}")
        };
        let name = format!("{stem} copy{suffix}{ext}");
        let dest = parent.join(&name);
        ws.check(&dest)?;
        match fs::symlink_metadata(&dest) {
            Ok(_) => {
                n += 1;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        copy_entry(&src, &dest)?;
        return ws.relative(&src.with_file_name(name));
    }
}

fn copy_entry(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_symlink() {
        let link = fs::read_link(src)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(link, dest);
        #[cfg(windows)]
        return if src.is_dir() {
            std::os::windows::fs::symlink_dir(link, dest)
        } else {
            std::os::windows::fs::symlink_file(link, dest)
        };
    }
    if meta.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        let mut input = open_regular(src)?.0;
        let mut output = File::create_new(dest)?;
        io::copy(&mut input, &mut output)?;
        output.set_times(
            fs::FileTimes::new()
                .set_accessed(meta.accessed()?)
                .set_modified(meta.modified()?),
        )?;
    } else {
        return Err(io::Error::other("Unsupported file type"));
    }
    fs::set_permissions(dest, meta.permissions())
}

pub(crate) async fn write(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: FsFileWriteRequestPayload,
) {
    let home = services.paseo_home.clone();
    let request_id = request.request_id.clone();
    let result = tokio::task::spawn_blocking(move || write_file(&home, &request))
        .await
        .map_err(io::Error::other)
        .and_then(|r| r)
        .unwrap_or_else(|e| FileWriteResult::Error {
            error: e.to_string(),
        });
    ctx.send_session(SessionOutboundMessage::FsFileWriteResponse {
        payload: Box::new(wire::FsFileWriteResponsePayload { request_id, result }),
    })
    .await;
}

const MAX_EDIT: u64 = 1024 * 1024;

fn matches_expected(meta: &fs::Metadata, request: &FsFileWriteRequestPayload) -> io::Result<bool> {
    if let Some(expected) = request
        .expected_revision
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        Ok(revision(meta).as_deref() == Some(expected))
    } else {
        Ok(modified_at(meta)? == request.expected_modified_at)
    }
}

fn write_file(home: &Path, request: &FsFileWriteRequestPayload) -> io::Result<FileWriteResult> {
    let bytes = request.content_encoding == Some(FileContentEncoding::Base64);
    let decoded;
    let content = if bytes {
        decoded = base64_decode_lenient(&request.content);
        decoded.as_slice()
    } else {
        request.content.as_bytes()
    };
    let too_large = || io::Error::other("File is too large to edit");
    if content.len() as u64 > MAX_EDIT {
        return Err(too_large());
    }
    let ws = Workspace::new(home, &request.cwd)?;
    let path = ws.requested(&request.path)?;
    let conflict = || FileWriteResult::Conflict {
        version: file_version(&request.cwd, &request.path),
    };
    let (target, file, meta) = match ws.target(&path).and_then(|target| {
        if target == ws.real {
            return Err(io::Error::other("Cannot write the workspace root"));
        }
        let (file, meta) = open_regular(&target)?;
        Ok((target, file, meta))
    }) {
        Ok(value) => value,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(conflict());
        }
        Err(e) => return Err(e),
    };
    if meta.len() > MAX_EDIT {
        return Err(too_large());
    }
    if !bytes {
        let mut current = Vec::new();
        file.take(MAX_EDIT + 1).read_to_end(&mut current)?;
        if current.len() as u64 > MAX_EDIT {
            return Err(too_large());
        }
        if super::file_explorer::looks_binary(&current) || std::str::from_utf8(&current).is_err() {
            return Err(io::Error::other("Binary files cannot be edited"));
        }
    }
    if !matches_expected(&meta, request)? {
        return Ok(conflict());
    }
    let temp = target.with_file_name(format!(".paseo-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.create_new(true).write(true).open(&temp)?;
    let result = (|| {
        out.set_permissions(meta.permissions())?;
        out.write_all(content)?;
        out.sync_all()?;
        drop(out);
        let latest = match ws.target(&path) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(conflict()),
            Err(e) => return Err(e),
        };
        if latest != target || !matches_expected(&fs::metadata(&latest)?, request)? {
            return Ok(conflict());
        }
        fs::rename(&temp, &target)?;
        let written = fs::metadata(&target)?;
        Ok(FileWriteResult::Written {
            modified_at: modified_at(&written)?,
            size: written.len(),
            revision: revision(&written),
        })
    })();
    if !matches!(result, Ok(FileWriteResult::Written { .. })) {
        let _ = fs::remove_file(temp);
    }
    result
}

// Match Node's Buffer.from(content, "base64"), including URL-safe input.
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
