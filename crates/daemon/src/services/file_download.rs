//! Single-use download credentials shared by the RPC and HTTP listener.
use super::file_explorer::{Workspace, file_version, open_regular};
use crate::{router::SessionContext, services::DaemonServices};
use paseo_protocol::{
    FileDownloadTokenRequestPayload, FileDownloadTokenResponsePayload, FileVersion,
    SessionOutboundMessage,
};
use std::{
    collections::HashMap,
    fmt::Write,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use uuid::Uuid;

struct Download {
    target: PathBuf,
    file_name: String,
    mime_type: String,
    expires: Instant,
}

#[derive(Default)]
pub(crate) struct TokenStore(Mutex<HashMap<String, Download>>);

impl TokenStore {
    fn issue(&self, entry: Download) -> String {
        let mut entries = self.0.lock().unwrap();
        let now = Instant::now();
        entries.retain(|_, item| item.expires > now);
        let id = Uuid::new_v4().to_string();
        entries.insert(id.clone(), entry);
        id
    }

    fn consume(&self, id: &str) -> Option<Download> {
        self.0
            .lock()
            .unwrap()
            .remove(id)
            .filter(|item| item.expires > Instant::now())
    }
}

fn inspect(home: &Path, cwd: &str, path: &str) -> io::Result<(Download, String, u64)> {
    let ws = Workspace::new(home, cwd)?;
    let requested = ws.requested(path)?;
    let target = ws.target(&requested)?;
    let (mime_type, size) = match file_version(cwd, path) {
        FileVersion::Ready {
            mime_type, size, ..
        } => (
            mime_type.unwrap_or_else(|| "application/octet-stream".into()),
            size,
        ),
        FileVersion::Missing { .. } => return Err(io::Error::other("File not found")),
        FileVersion::Error { error, .. } => return Err(io::Error::other(error)),
    };
    let file_name = requested
        .file_name()
        .ok_or_else(|| io::Error::other("Requested path is not a file"))?
        .to_string_lossy()
        .into_owned();
    Ok((
        Download {
            target,
            file_name,
            mime_type,
            expires: Instant::now() + Duration::from_secs(60),
        },
        ws.relative(&requested)?,
        size,
    ))
}

pub(crate) async fn token(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: FileDownloadTokenRequestPayload,
) {
    let cwd = request.cwd.trim().to_owned();
    let path = request.path.clone();
    let home = services.paseo_home.clone();
    let result = tokio::task::spawn_blocking(move || inspect(&home, &cwd, &path))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    let mut payload = FileDownloadTokenResponsePayload {
        request_id: request.request_id,
        cwd: if request.cwd.trim().is_empty() {
            request.cwd
        } else {
            request.cwd.trim().to_owned()
        },
        path: request.path,
        token: None.into(),
        file_name: None.into(),
        mime_type: None.into(),
        size: None.into(),
        error: None.into(),
    };
    match result {
        Ok((entry, path, size)) => {
            payload.path = path;
            payload.file_name = Some(entry.file_name.clone()).into();
            payload.mime_type = Some(entry.mime_type.clone()).into();
            payload.size = Some(size).into();
            payload.token = Some(services.download_tokens.issue(entry)).into();
        }
        Err(error) => payload.error = Some(error.to_string()).into(),
    }
    ctx.send_session(SessionOutboundMessage::FileDownloadTokenResponse {
        payload: Box::new(payload),
    })
    .await;
}

// Read only enough to classify the route, then replay the bytes for either
// parser. Unlike TCP peek, this also works on fragmented Unix socket requests.
// `peer` is the TCP client. `agents_only` leaves just the routes local agents call.
pub(crate) async fn route<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    (mut reader, mut writer): (R, W),
    services: &DaemonServices,
    peer: Option<std::net::IpAddr>,
    agents_only: bool,
) -> io::Result<Option<impl AsyncRead + AsyncWrite + Unpin + use<R, W>>> {
    let policy = peer.map(|_| &services.daemon_config.policy);
    const PREFIX: &[u8] = b"GET /api/files/download";
    let status_routes: &[&[u8]] = &[b"GET /api/status", b"OPTIONS /api/status"];
    const ACTIVITY: &[u8] = b"POST /api/terminal-activity";
    // The longest route and the byte after it.
    let mut buf = [0; b"OPTIONS /_internal/mcp/agents".len() + 1];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut n = 0;
    let mcp: &[&[u8]] = &[
        b"POST /_internal/mcp/agents",
        b"GET /_internal/mcp/agents",
        b"DELETE /_internal/mcp/agents",
        b"OPTIONS /_internal/mcp/agents",
    ];
    // The MCP Server for clients outside Paseo, and what follows its paths.
    let external: &[(&[u8], &[u8])] = &[
        (b"POST /mcp", b"?/ "),
        (b"GET /mcp", b"?/ "),
        (b"HEAD /mcp", b"?/ "),
        (b"DELETE /mcp", b"?/ "),
        (b"OPTIONS /mcp", b"?/ "),
        (b"GET /oauth", b"/"),
        (b"POST /oauth", b"/"),
        (b"GET /.well-known/oauth", b"-"),
    ];
    while PREFIX.starts_with(&buf[..n])
        || status_routes
            .iter()
            .any(|prefix| prefix.starts_with(&buf[..n]))
        || mcp.iter().any(|prefix| prefix.starts_with(&buf[..n]))
        || external
            .iter()
            .any(|(prefix, _)| prefix.starts_with(&buf[..n]))
        || ACTIVITY.starts_with(&buf[..n])
    {
        let count = tokio::time::timeout_at(deadline, reader.read(&mut buf[n..])).await??;
        if count == 0 {
            return Ok(None);
        }
        n += count;
    }
    let selects = |route: &[u8]| matches!(buf[..n].strip_prefix(route), Some([b'?' | b' ', ..]));
    let download = selects(PREFIX);
    let reader = io::Cursor::new(buf).take(n as u64).chain(reader);
    if selects(ACTIVITY) {
        let mut reader = BufReader::new(reader);
        let head = tokio::time::timeout_at(deadline, read_head(&mut reader)).await??;
        super::mcp_http::serve_terminal_activity(reader, writer, services, peer, &head).await?;
        return Ok(None);
    }
    if mcp.iter().any(|route| selects(route)) {
        let mut reader = BufReader::new(reader);
        let head = tokio::time::timeout_at(deadline, read_head(&mut reader)).await??;
        super::mcp_http::serve(reader, writer, services, policy.is_some(), &head).await?;
        return Ok(None);
    }
    if agents_only {
        // Closing with the request unread would reset the reply.
        tokio::time::timeout_at(deadline, read_head(BufReader::new(reader))).await??;
        reject(&mut writer, "404 Not Found", "Not found").await?;
        return Ok(None);
    }
    let is_external = external.iter().any(|(prefix, next)| {
        matches!(buf[..n].strip_prefix(*prefix), Some([byte, ..]) if next.contains(byte))
    });
    if is_external {
        let mut reader = BufReader::new(reader);
        let head = tokio::time::timeout_at(deadline, read_head(&mut reader)).await??;
        let host = super::mcp_http::Request::parse(&head)
            .and_then(|request| request.header("Host").map(str::to_owned));
        if let Some(policy) = policy
            && !host.is_some_and(|host| policy.borrow().allows_host(&host))
        {
            reject(&mut writer, "403 Forbidden", "Invalid Host header").await?;
            return Ok(None);
        }
        services
            .mcp_server
            .serve(reader, writer, &head, false)
            .await?;
        return Ok(None);
    }
    let status = status_routes.iter().any(|route| selects(route));
    if !download && !status {
        return Ok(Some(tokio::io::join(reader, writer)));
    }
    let head = tokio::time::timeout_at(deadline, read_head(BufReader::new(reader))).await??;
    let header = |name: &str| {
        head.split(|b| *b == b'\n').skip(1).find_map(|line| {
            let (key, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
    };
    if let Some(policy) = policy
        && !header("Host").is_some_and(|h| policy.borrow().allows_host(h))
    {
        reject(&mut writer, "403 Forbidden", "Invalid Host header").await?;
        return Ok(None);
    }
    if status {
        let host = header("Host").unwrap_or_default();
        let cors = match header("Origin") {
            Some(origin)
                if !origin.is_empty()
                    && !origin.chars().any(char::is_control)
                    && services
                        .daemon_config
                        .policy
                        .borrow()
                        .allows_origin(origin, host) =>
            {
                format!(
                    "Access-Control-Allow-Origin: {origin}\r\n\
                     Vary: Origin\r\n\
                     Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
                     Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
                     Access-Control-Allow-Credentials: true\r\n"
                )
            }
            _ => String::new(),
        };
        if head.starts_with(b"OPTIONS ") {
            let response = format!("HTTP/1.1 204 No Content\r\n{cors}Connection: close\r\n\r\n");
            writer.write_all(response.as_bytes()).await?;
            return Ok(None);
        }
        let allowed = match peer {
            Some(peer) => Box::pin(crate::transport::admission::http(services, peer, &head)).await,
            None => services
                .password
                .authorize_http(header("Authorization"), |token| {
                    services.matches_local_credential(token)
                })
                .await
                .map_err(|super::password::HttpRejection(status, error)| {
                    (status, serde_json::json!({"error": error}))
                }),
        };
        if let Err((status, body)) = allowed {
            send_json(&mut writer, &status.to_string(), &cors, body).await?;
            return Ok(None);
        }
        let info = services.server_info();
        let mut body = serde_json::json!({
            "status": info.status,
            "serverId": info.server_id,
            "hostname": info.hostname,
            "version": info.version,
            "listen": services.bound_listen(),
            "passwordConfigured": services.password.configured(),
            "passwordManagedByEnv": services.password.managed_by_env(),
        });
        if let paseo_protocol::OptionalNullable::Value(kind) = &info.machine_kind {
            body["machineKind"] = serde_json::json!(kind);
        }
        send_json(&mut writer, "200 OK", &cors, body).await?;
        return Ok(None);
    }
    let Some(token) = read_token(&head) else {
        reject(&mut writer, "400 Bad Request", "Missing download token").await?;
        return Ok(None);
    };
    serve(writer, &services.download_tokens, &token).await?;
    Ok(None)
}

pub(super) async fn read_head(stream: impl tokio::io::AsyncBufRead + Unpin) -> io::Result<Vec<u8>> {
    let mut reader = stream.take(16384);
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if reader.read_until(b'\n', &mut head).await? == 0 {
            return Ok(Vec::new());
        }
    }
    Ok(head)
}

fn read_token(head: &[u8]) -> Option<String> {
    let line = head
        .split(|b| *b == b'\r')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())?;
    let (_, query) = line
        .split_whitespace()
        .nth(1)
        .and_then(|uri| uri.split_once('?'))?;
    let mut tokens = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("token="));
    tokens
        .next()
        .filter(|v| !v.is_empty() && tokens.next().is_none())
        .map(str::to_owned)
}

fn disposition(name: &str) -> String {
    let mut value = String::from("attachment; filename=\"");
    let mut extended = name
        .as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit());
    // Upstream's ASCII fallback replaces each non-printable UTF-16 code unit.
    for unit in name.encode_utf16() {
        if (32..=126).contains(&unit) {
            let c = unit as u8 as char;
            if matches!(c, '"' | '\\') {
                value.push('\\');
            }
            value.push(c);
        } else {
            value.push('?');
            extended = true;
        }
    }
    value.push('"');
    if extended {
        value.push_str("; filename*=UTF-8''");
        for b in name.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.!~".contains(&b) {
                value.push(b as char);
            } else {
                write!(value, "%{b:02X}").unwrap();
            }
        }
    }
    value
}

async fn reject(
    stream: &mut (impl AsyncWrite + Unpin),
    status: &str,
    message: &str,
) -> io::Result<()> {
    send_json(stream, status, "", serde_json::json!({"error":message})).await
}

async fn send_json(
    stream: &mut (impl AsyncWrite + Unpin),
    status: &str,
    cors: &str,
    body: serde_json::Value,
) -> io::Result<()> {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\n{cors}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

async fn serve(
    mut stream: impl AsyncWrite + Unpin,
    tokens: &TokenStore,
    token: &str,
) -> io::Result<()> {
    let Some(entry) = tokens.consume(token) else {
        return reject(&mut stream, "403 Forbidden", "Invalid or expired token").await;
    };
    let target = entry.target;
    let opened = tokio::task::spawn_blocking(move || {
        // A parent may have been replaced by a symlink since issuance.
        if target.canonicalize()? != target {
            return Err(io::Error::other("File not found"));
        }
        open_regular(&target)
    })
    .await;
    let Ok(Ok((file, metadata))) = opened else {
        return reject(&mut stream, "404 Not Found", "File not found").await;
    };
    let size = metadata.len();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Disposition: {}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n",
        entry.mime_type,
        disposition(&entry.file_name)
    );
    stream.write_all(head.as_bytes()).await?;
    let mut file = tokio::fs::File::from_std(file).take(size);
    tokio::io::copy(&mut file, &mut stream).await?;
    Ok(())
}
