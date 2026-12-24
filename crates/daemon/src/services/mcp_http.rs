//! Stateless agent MCP over the daemon's shared HTTP/WebSocket listener.
use super::{
    DaemonServices,
    paseo_tools::{
        ToolCaller, ToolContext, ToolScope,
        mcp::{HTTP_SERVER_INFO, MODERN_VERSION, McpServerInfo, VERSION_KEY, handle_mcp_message},
    },
};
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::{io, panic::AssertUnwindSafe, time::Duration};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::http::StatusCode;

pub(super) const BODY_LIMIT: usize = 4 * 1024 * 1024;
/// Where agent hooks report what the terminal they run in is doing.
pub(super) const TERMINAL_ACTIVITY_PATH: &str = "/api/terminal-activity";
/// Upstream's `express.json()` default. Reports are tiny, and anyone local can send one.
const ACTIVITY_LIMIT: u64 = 100 * 1024;

// Read the same normalized live view as get_daemon_config_request.
async fn mcp_enabled(services: &DaemonServices) -> Option<bool> {
    use crate::router::{OutboundFrame, SessionContext, outbound_channel};
    use paseo_protocol::{SessionOutboundMessage, WSOutboundMessage, decode_ws_outbound};
    let (_sender, signal) = tokio::sync::watch::channel(false);
    let (outbound, mut frames) = outbound_channel(1, signal.clone());
    let ctx = SessionContext::new(0, outbound, signal);
    services.daemon_config.get(&ctx, "mcp".into()).await;
    let OutboundFrame::Text(text) = frames.try_recv().ok()? else {
        return None;
    };
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::GetDaemonConfigResponse { payload },
    } = decode_ws_outbound(&text).ok()?
    else {
        return None;
    };
    payload.config["mcp"]["enabled"].as_bool()
}

enum Framing {
    Chunked,
    Length(usize),
}

pub(super) struct Request<'a> {
    pub(super) method: &'a str,
    pub(super) path: &'a str,
    pub(super) query: &'a str,
    headers: &'a str,
}

impl<'a> Request<'a> {
    pub(super) fn parse(head: &'a [u8]) -> Option<Self> {
        let (line, headers) = std::str::from_utf8(head).ok()?.split_once("\r\n")?;
        let (method, rest) = line.split_once(' ')?;
        let (path, _) = rest.split_once(' ')?;
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        Some(Self {
            method,
            path,
            query,
            headers,
        })
    }

    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers.split("\r\n").find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.eq_ignore_ascii_case(name) && !value.contains(['\r', '\n'])).then(|| value.trim())
        })
    }

    fn allows_origin(&self, services: &DaemonServices, origin: &str) -> bool {
        services
            .daemon_config
            .policy
            .borrow()
            .allows_origin(origin, self.header("Host").unwrap_or_default())
    }

    fn cors(&self, services: &DaemonServices) -> String {
        let Some(origin) = self.header("Origin") else {
            return String::new();
        };
        if !self.allows_origin(services, origin) {
            return String::new();
        }
        let mut headers = format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n");
        if self.method == "OPTIONS" {
            let allowed = self.header("Access-Control-Request-Headers").unwrap_or("Content-Type, Authorization, Accept, mcp-session-id, mcp-protocol-version, mcp-method, mcp-name");
            headers.push_str(&format!("Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: {allowed}\r\nAccess-Control-Expose-Headers: mcp-session-id\r\n"));
        }
        headers
    }

    /// The agent that asks, or nobody in particular when the owner does. An agent's token speaks
    /// for that agent only. Over TCP the owner needs the password, even when the daemon has none.
    async fn caller(
        &self,
        password: &super::password::PasswordStore,
        tcp: bool,
    ) -> Result<Option<String>, Response> {
        let header = self.header("Authorization");
        let asked = self.query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key) == "callerAgentId").then(|| decode(value))
        });
        let token = header.and_then(|header| header.strip_prefix("Bearer "));
        if let Some(agent) = token.and_then(|token| password.agent_of_mcp_token(token.trim())) {
            return if asked.as_ref().is_some_and(|asked| asked != agent) {
                let error = json!({"error":"callerAgentId does not match token"});
                Err(json_response(StatusCode::FORBIDDEN, error))
            } else {
                Ok(Some(agent.to_owned()))
            };
        }
        let rejected = |super::password::HttpRejection(status, error)| {
            json_response(status, json!({"error": error}))
        };
        if tcp && password.hash().is_none() {
            let status = StatusCode::UNAUTHORIZED;
            return Err(rejected(super::password::HttpRejection(
                status,
                "Unauthorized",
            )));
        }
        password
            .authorize_http(header, |_| false)
            .await
            .map_err(rejected)?;
        Ok(asked.filter(|id| !id.is_empty()))
    }

    fn framing(&self) -> io::Result<Framing> {
        let mut length = None;
        let mut chunked = false;
        for line in self.headers.split("\r\n").filter(|line| !line.is_empty()) {
            let (key, value) = line.split_once(':').ok_or(io::ErrorKind::InvalidData)?;
            if key.trim() != key || value.contains(['\r', '\n']) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let value = value.trim_matches([' ', '\t']);
            if key.eq_ignore_ascii_case("Content-Length") {
                if chunked || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let size = value.parse::<usize>().map_err(io::Error::other)?;
                if length.replace(size).is_some_and(|old| old != size) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            } else if key.eq_ignore_ascii_case("Transfer-Encoding") {
                if chunked || length.is_some() || !value.eq_ignore_ascii_case("chunked") {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                chunked = true;
            }
        }
        Ok(if chunked {
            Framing::Chunked
        } else {
            Framing::Length(length.unwrap_or_default())
        })
    }

    /// `None` for a chunked body or a broken header.
    pub(super) fn content_length(&self) -> Option<usize> {
        match self.framing().ok()? {
            Framing::Length(length) => Some(length),
            Framing::Chunked => None,
        }
    }

    /// The content type without its parameters, in lowercase.
    pub(super) fn media_type(&self) -> Option<String> {
        let value = self.header("Content-Type")?;
        let media_type = value.split(';').next().unwrap_or_default();
        Some(media_type.trim().to_ascii_lowercase())
    }

    pub(super) async fn body(
        &self,
        mut reader: impl AsyncBufRead + Unpin,
        limit: usize,
    ) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        match self.framing()? {
            Framing::Chunked => loop {
                let mut line = String::new();
                let n = (&mut reader).take(1024).read_line(&mut line).await?;
                if n == 0 || !line.ends_with("\r\n") {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16)
                    .map_err(io::Error::other)?;
                if size == 0 {
                    read_trailers(&mut reader).await?;
                    break;
                }
                append(&mut reader, &mut body, size, limit).await?;
                if reader.read_u16().await? != u16::from_be_bytes(*b"\r\n") {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            },
            Framing::Length(size) => append(&mut reader, &mut body, size, limit).await?,
        }
        Ok(body)
    }

    fn validate_protocol(&self, message: &Value) -> Result<(), Response> {
        let version = self.header("mcp-protocol-version");
        let meta = &message["params"]["_meta"];
        if message.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["params"]["_meta"].get(VERSION_KEY).is_some())
        }) {
            return Err(rpc_error(
                StatusCode::BAD_REQUEST,
                -32600,
                "Modern MCP requests cannot be batched",
            ));
        }
        if meta.get(VERSION_KEY).is_none() && version.is_none_or(|v| v < MODERN_VERSION) {
            return Ok(());
        }
        let client = meta.get("io.modelcontextprotocol/clientInfo");
        if !meta[VERSION_KEY].is_string()
            || !meta["io.modelcontextprotocol/clientCapabilities"].is_object()
            || client.is_some_and(|info| !info["name"].is_string() || !info["version"].is_string())
        {
            return Err(rpc_error(
                StatusCode::BAD_REQUEST,
                -32602,
                "Invalid MCP request metadata",
            ));
        }
        if version != meta[VERSION_KEY].as_str()
            || self.header("mcp-method") != message["method"].as_str()
            || (message["method"] == "tools/call"
                && self.header("mcp-name") != message["params"]["name"].as_str())
        {
            return Err(rpc_error(
                StatusCode::BAD_REQUEST,
                -32020,
                "MCP headers do not match request",
            ));
        }
        if version != Some(MODERN_VERSION) {
            return Err(json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "jsonrpc":"2.0","id":message["id"],"error":{"code":-32022,"message":"Unsupported protocol version",
                    "data":{"supportedVersions":[MODERN_VERSION],"requestedVersion":version}}
                }),
            ));
        }
        Ok(())
    }

    async fn respond(
        &self,
        reader: impl AsyncBufRead + Unpin,
        services: &DaemonServices,
        tcp: bool,
    ) -> Response {
        if tcp
            && !self
                .header("Host")
                .is_some_and(|h| services.daemon_config.policy.borrow().allows_host(h))
        {
            return json_response(
                StatusCode::FORBIDDEN,
                json!({"error":"Invalid Host header"}),
            );
        }
        if self.method == "OPTIONS" {
            return empty(StatusCode::NO_CONTENT);
        }
        if matches!(self.method, "POST" | "GET" | "DELETE")
            && let Some(origin) = self.header("Origin")
            && !self.allows_origin(services, origin)
        {
            return json_response(StatusCode::FORBIDDEN, json!({"error":"Origin not allowed"}));
        }
        // Before anything else that would tell a stranger about the daemon.
        let caller = match self.caller(&services.password, tcp).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
        let Some(enabled) = mcp_enabled(services).await else {
            return internal_error();
        };
        if !enabled {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({"error":"Agent MCP endpoint disabled"}),
            );
        }
        if self.method != "POST" {
            return rpc_error(StatusCode::METHOD_NOT_ALLOWED, -32000, "Method not allowed");
        }
        let message = match self.message(reader, BODY_LIMIT).await {
            Ok(message) => message,
            Err(response) => return response,
        };
        let Ok(scope) = scope(services, caller).await else {
            return internal_error();
        };
        self.answer(message, &services.tool_context, &scope, &HTTP_SERVER_INFO)
            .await
    }

    /// The MCP message of a POST. `Err` already answers the client.
    pub(super) async fn message(
        &self,
        reader: impl AsyncBufRead + Unpin,
        limit: usize,
    ) -> Result<Value, Response> {
        if self.media_type().as_deref() != Some("application/json") {
            return Err(rpc_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                -32000,
                "Unsupported Media Type: Content-Type must be application/json",
            ));
        }
        let read = self.body(reader, limit);
        let body = match tokio::time::timeout(Duration::from_secs(10), read).await {
            Ok(Ok(body)) => body,
            Ok(Err(e)) if e.kind() == io::ErrorKind::FileTooLarge => {
                return Err(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"error":"Payload too large"}),
                ));
            }
            Err(_) => return Err(empty(StatusCode::REQUEST_TIMEOUT)),
            _ => return Err(parse_error()),
        };
        let message = serde_json::from_slice(&body).map_err(|_| parse_error())?;
        self.validate_protocol(&message)?;
        Ok(message)
    }

    pub(super) async fn answer(
        &self,
        message: Value,
        ctx: &ToolContext,
        scope: &ToolScope,
        info: &McpServerInfo,
    ) -> Response {
        if message.as_array().is_some_and(Vec::is_empty) {
            return rpc_error(StatusCode::OK, -32600, "Invalid Request");
        }
        let batch = message.is_array();
        let messages = match message {
            Value::Array(items) => items,
            single => vec![single],
        };
        let mut replies = Vec::new();
        for message in messages {
            if let Some(reply) = handle_mcp_message(ctx, scope, info, message).await {
                replies.push(reply);
            }
        }
        if replies.is_empty() {
            return empty(StatusCode::ACCEPTED);
        }
        let accept = self.header("Accept").unwrap_or("*/*").to_ascii_lowercase();
        if accept.contains("text/event-stream")
            && !accept.contains("application/json")
            && !accept.contains("*/*")
        {
            let events = replies
                .iter()
                .map(|reply| format!("event: message\ndata: {reply}\n\n"))
                .collect();
            return (StatusCode::OK, "text/event-stream", events);
        }
        json_response(
            StatusCode::OK,
            if batch {
                Value::Array(replies)
            } else {
                replies.pop().unwrap()
            },
        )
    }
}

impl Request<'_> {
    /// Upstream `createTerminalActivityRouteHandler`: the terminal's own token authorizes the
    /// report, so the daemon password does not apply.
    async fn record_activity(
        &self,
        reader: impl AsyncBufRead + Unpin,
        services: &DaemonServices,
        peer: Option<std::net::IpAddr>,
    ) -> Response {
        use paseo_protocol::TerminalActivityState;
        if peer.is_some()
            && !self
                .header("Host")
                .is_some_and(|h| services.daemon_config.policy.borrow().allows_host(h))
        {
            return json_response(
                StatusCode::FORBIDDEN,
                json!({"error":"Invalid Host header"}),
            );
        }
        // Only the hooks of agents on this machine report.
        if !peer.is_some_and(|ip| ip.to_canonical().is_loopback()) {
            return json_response(StatusCode::FORBIDDEN, json!({"error":"Forbidden"}));
        }
        let body = self.body(reader.take(ACTIVITY_LIMIT), BODY_LIMIT);
        let report = match tokio::time::timeout(Duration::from_secs(10), body).await {
            Ok(Ok(body)) => serde_json::from_slice::<Value>(&body).unwrap_or_default(),
            _ => Value::Null,
        };
        let state = match report["state"].as_str() {
            Some("running") => Some(TerminalActivityState::Working),
            Some("idle") => Some(TerminalActivityState::Idle),
            Some("needs-input") => Some(TerminalActivityState::Attention),
            _ => None,
        };
        let (Some(id), Some(token), Some(state)) = (
            report["terminalId"].as_str(),
            report["token"].as_str(),
            state,
        ) else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error":"Invalid terminal activity report"}),
            );
        };
        if services
            .workspace
            .terminals()
            .report_activity(id, token, state)
        {
            empty(StatusCode::NO_CONTENT)
        } else {
            json_response(StatusCode::FORBIDDEN, json!({"error":"Forbidden"}))
        }
    }
}

pub(super) async fn serve_terminal_activity(
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    services: &DaemonServices,
    peer: Option<std::net::IpAddr>,
    head: &[u8],
) -> io::Result<()> {
    let Some(request) = Request::parse(head) else {
        return Ok(());
    };
    let response = request.record_activity(reader, services, peer).await;
    write_response(writer, response, "").await
}

async fn read_trailers(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
    let mut trailers = reader.take(16 * 1024);
    let mut line = Vec::new();
    loop {
        line.clear();
        trailers.read_until(b'\n', &mut line).await?;
        if !line.ends_with(b"\r\n") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if line == b"\r\n" {
            return Ok(());
        }
    }
}

async fn append(
    reader: &mut (impl AsyncBufRead + Unpin),
    body: &mut Vec<u8>,
    size: usize,
    limit: usize,
) -> io::Result<()> {
    let offset = body.len();
    if size > limit - offset {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    body.resize(offset + size, 0);
    reader.read_exact(&mut body[offset..]).await?;
    Ok(())
}

fn decode(raw: &str) -> String {
    let mut bytes = raw.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut pair = bytes.clone();
            if let Some(high) = pair.next().and_then(|c| (c as char).to_digit(16))
                && let Some(low) = pair.next().and_then(|c| (c as char).to_digit(16))
            {
                decoded.push((high * 16 + low) as u8);
                bytes = pair;
                continue;
            }
        }
        decoded.push(if byte == b'+' { b' ' } else { byte });
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

async fn scope(services: &DaemonServices, caller: Option<String>) -> Result<ToolScope, String> {
    let Some(id) = caller else {
        return Ok(ToolScope::TopLevel);
    };
    let Some(record) = services
        .agent
        .tool_records()
        .await?
        .into_iter()
        .find(|r| r.id == id)
    else {
        return Ok(ToolScope::UnknownAgent(id));
    };
    Ok(ToolScope::Agent(ToolCaller {
        agent_id: record.id,
        cwd: record.cwd,
        workspace_id: record.workspace_id,
        provider_id: record.provider,
    }))
}

pub(super) type Response = (StatusCode, &'static str, String);
fn empty(status: StatusCode) -> Response {
    (status, "", String::new())
}
fn json_response(status: StatusCode, value: Value) -> Response {
    (status, "application/json", value.to_string())
}
fn rpc_error(status: StatusCode, code: i32, message: &str) -> Response {
    json_response(
        status,
        json!({"jsonrpc":"2.0","error":{"code":code,"message":message},"id":null}),
    )
}
fn parse_error() -> Response {
    rpc_error(StatusCode::BAD_REQUEST, -32700, "Parse error")
}
fn internal_error() -> Response {
    rpc_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        -32603,
        "Internal MCP server error",
    )
}

pub(super) async fn serve(
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    services: &DaemonServices,
    tcp: bool,
    head: &[u8],
) -> io::Result<()> {
    let Some(request) = Request::parse(head) else {
        return Ok(());
    };
    let response = AssertUnwindSafe(request.respond(reader, services, tcp))
        .catch_unwind()
        .await
        .unwrap_or_else(|_| internal_error());
    write_response(writer, response, &request.cors(services)).await
}

pub(super) async fn write_response(
    mut writer: impl AsyncWrite + Unpin,
    (status, mime, body): Response,
    cors: &str,
) -> io::Result<()> {
    let mut headers = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{cors}");
    if !mime.is_empty() {
        headers.push_str(&format!("Content-Type: {mime}\r\n"));
    }
    if status != StatusCode::NO_CONTENT {
        headers.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    headers.push_str("\r\n");
    writer.write_all(headers.as_bytes()).await?;
    writer.write_all(body.as_bytes()).await?;
    writer.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runtime_capability_and_password_queue() {
        let home = tempfile::tempdir().unwrap();
        let load = || super::super::password::PasswordStore::load(home.path(), None).unwrap();
        let password = load();
        password.install(
            Some(paseo_core::auth::bcrypt_hash("secret", 4).unwrap()),
            None,
        );
        password
            .mcp_addr
            .set("0.0.0.0:4321".parse().unwrap())
            .unwrap();
        let config = password.runtime_mcp_servers("agent").unwrap();
        assert_eq!(
            config["paseo"]["url"],
            "http://127.0.0.1:4321/_internal/mcp/agents?callerAgentId=agent"
        );
        let header = format!(
            "Authorization: {}\r\n",
            config["paseo"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
        );
        let valid = Request {
            method: "POST",
            path: "",
            query: "",
            headers: &header,
        };
        let wrong = Request {
            headers: "Authorization: Bearer wrong\r\n",
            ..valid
        };
        assert_eq!(
            valid.caller(&password, true).await.unwrap().as_deref(),
            Some("agent")
        );
        let other = Request {
            query: "callerAgentId=other",
            ..valid
        };
        assert_eq!(
            other.caller(&password, true).await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        // Neither another daemon's token nor silence speaks for anyone.
        let strangers = load();
        let silent = Request {
            headers: "",
            ..valid
        };
        for request in [&valid, &silent] {
            assert_eq!(
                request.caller(&strangers, true).await.unwrap_err().0,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(silent.caller(&strangers, false).await.unwrap(), None);
        for _ in 0..4 {
            assert_eq!(
                wrong.caller(&password, true).await.unwrap_err().0,
                StatusCode::UNAUTHORIZED
            );
        }
        // Poll once per request to occupy two workers and all sixteen queue slots.
        let mut pending = Vec::new();
        for _ in 0..18 {
            let mut attempt = Box::pin(wrong.caller(&password, true));
            assert!(futures_util::poll!(&mut attempt).is_pending());
            pending.push(attempt);
        }
        let (status, _, body) = wrong.caller(&password, true).await.unwrap_err();
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body, r#"{"error":"Too many authentication attempts"}"#);
        assert!(valid.caller(&password, true).await.is_ok());
        drop(pending);
    }

    #[tokio::test]
    async fn rejects_password_rotated_during_verification() {
        let home = tempfile::tempdir().unwrap();
        let password = super::super::password::PasswordStore::load(home.path(), None).unwrap();
        let hash = |value| Some(paseo_core::auth::bcrypt_hash(value, 4).unwrap());
        password.install(hash("old"), None);
        let request = Request {
            method: "POST",
            path: "",
            query: "",
            headers: "Authorization: Bearer old\r\n",
        };
        assert!(request.caller(&password, true).await.is_ok());
        let mut pending = std::pin::pin!(request.caller(&password, true));
        assert!(futures_util::poll!(&mut pending).is_pending());
        password.install(hash("new"), None);
        assert!(pending.await.is_err());
    }
}
