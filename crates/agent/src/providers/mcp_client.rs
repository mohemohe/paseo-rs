//! MCP servers that Paseo connects to itself, for providers that cannot load one for a single
//! session (upstream `mcp-client-connection.ts`).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::oneshot;

use super::stdio_rpc::{JsonRpcIncoming, JsonRpcProcess};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(2);
const PROTOCOL_VERSION: &str = "2025-11-25";

pub(super) struct McpTool {
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
}

/// What to connect to, kept so that an expired session can be opened again.
pub(super) struct McpServer {
    pub name: String,
    pub config: Value,
    /// Where a stdio server starts.
    pub cwd: PathBuf,
    /// What a stdio server's own `env` overlays.
    pub env: BTreeMap<String, String>,
    /// What a stdio server starts behind, like its agent.
    pub wrap: Vec<String>,
    pub client_name: &'static str,
}

/// Resolves with the reason to give up on a call.
pub(super) type Stop<'a> = Pin<&'a mut (dyn Future<Output = String> + Send)>;

pub(super) struct McpConnection {
    pub tools: Vec<McpTool>,
    /// What the server tells the model about itself.
    pub instructions: Option<String>,
    server: McpServer,
    client: tokio::sync::Mutex<Arc<Client>>,
    closed: AtomicBool,
}

impl McpConnection {
    pub(super) async fn connect(server: McpServer) -> Result<Self, String> {
        let (client, tools, instructions) = open(&server).await?;
        Ok(Self {
            tools,
            instructions,
            server,
            client: tokio::sync::Mutex::new(Arc::new(client)),
            closed: AtomicBool::new(false),
        })
    }

    /// The tool's `CallToolResult`.
    pub(super) async fn call_tool(
        &self,
        name: &str,
        args: &Value,
        mut stop: Stop<'_>,
    ) -> Result<Value, String> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(format!(
                "MCP tool {name} is unavailable after its connection closed"
            ));
        }
        let params = json!({"name": name, "arguments": args});
        let client = self.client.lock().await.clone();
        let result = client
            .request("tools/call", params.clone(), stop.as_mut())
            .await;
        match result {
            Err(Failure::Expired) => {
                let client = self.renew(&client).await?;
                let result = client.request("tools/call", params, stop).await;
                result.map_err(Failure::message)
            }
            result => result.map_err(Failure::message),
        }
    }

    /// A stateful HTTP server forgets a session when it restarts or expires it, and answers 404.
    /// The protocol then asks the client to start a new one.
    async fn renew(&self, stale: &Arc<Client>) -> Result<Arc<Client>, String> {
        let mut current = self.client.lock().await;
        if Arc::ptr_eq(&current, stale) {
            let (client, ..) = open(&self.server).await?;
            *current = Arc::new(client);
        }
        Ok(current.clone())
    }

    pub(super) async fn close(&self) {
        if !self.closed.swap(true, Ordering::Relaxed) {
            self.client.lock().await.close().await;
        }
    }
}

async fn open(server: &McpServer) -> Result<(Client, Vec<McpTool>, Option<String>), String> {
    let connect = async {
        let client = Client::start(server).await?;
        let mut never = std::pin::pin!(std::future::pending::<String>());
        let hello = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": server.client_name, "version": "1.0.0"},
        });
        let request = client.request("initialize", hello, never.as_mut());
        let started = request.await.map_err(Failure::message)?;
        if let Client::Http(http) = &client {
            http.state().version = started["protocolVersion"].as_str().map(str::to_owned);
        }
        client
            .notify("notifications/initialized", Value::Null)
            .await?;
        let instructions = started["instructions"].as_str().map(str::to_owned);
        if started["capabilities"]["tools"].is_null() {
            return Ok((client, Vec::new(), instructions));
        }
        let listed = client
            .request("tools/list", json!({}), never)
            .await
            .map_err(Failure::message)?;
        let tools = listed["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| {
                Some(McpTool {
                    name: tool["name"].as_str()?.to_owned(),
                    title: tool["title"].as_str().map(str::to_owned),
                    description: tool["description"].as_str().unwrap_or_default().to_owned(),
                    input_schema: tool["inputSchema"].clone(),
                })
            })
            .collect();
        Ok((client, tools, instructions))
    };
    tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| {
            let seconds = CONNECT_TIMEOUT.as_secs();
            format!("MCP server did not connect within {seconds} seconds")
        })?
}

enum Failure {
    /// The server no longer knows the session.
    Expired,
    Other(String),
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Expired => "The MCP server ended the session".to_owned(),
            Self::Other(message) => message,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

enum Client {
    Stdio(Arc<JsonRpcProcess>),
    Http(HttpClient),
    Sse(SseClient),
}

impl Client {
    async fn start(server: &McpServer) -> Result<Self, String> {
        let config = &server.config;
        match config["type"].as_str() {
            Some("stdio") => {
                let command = config["command"]
                    .as_str()
                    .ok_or("The MCP server has no command")?;
                let args: Vec<String> = config["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|arg| arg.as_str().map(str::to_owned))
                    .collect();
                let mut env = server.env.clone();
                env.extend(string_entries(&config["env"]));
                // A bare name comes from `PATH`, and a path starts where the server does.
                let command = match Path::new(command) {
                    path if path.components().count() > 1 => server.cwd.join(path),
                    name => name.to_owned(),
                };
                let executable = super::manifest::locate_executable(&command, &env)?;
                let (executable, args) =
                    super::session::wrapped_command(&server.wrap, executable, &args);
                let (rpc, mut incoming) =
                    JsonRpcProcess::spawn(&server.name, &executable, &args, &server.cwd, &env)?;
                let rpc = Arc::new(rpc);
                let peer = Arc::downgrade(&rpc);
                tokio::spawn(async move {
                    while let Some(message) = incoming.recv().await {
                        if let JsonRpcIncoming::ServerRequest { id, method, .. } = message
                            && let Some(rpc) = peer.upgrade()
                        {
                            let _ = match method.as_str() {
                                "ping" => rpc.respond(id, json!({})).await,
                                _ => rpc.respond_error(id, -32601, "Method not found").await,
                            };
                        }
                    }
                });
                Ok(Self::Stdio(rpc))
            }
            Some("http") => Ok(Self::Http(HttpClient {
                endpoint: Endpoint::new(config)?,
                next_id: AtomicU64::new(1),
                state: Mutex::default(),
            })),
            Some("sse") => SseClient::connect(Endpoint::new(config)?)
                .await
                .map(Self::Sse),
            other => Err(format!(
                "Unsupported MCP server type: {}",
                other.unwrap_or("none")
            )),
        }
    }

    async fn request(&self, method: &str, params: Value, stop: Stop<'_>) -> Result<Value, Failure> {
        let next_id = match self {
            Self::Stdio(rpc) => {
                let result = rpc.request_until(method, params, stop).await;
                return result.map_err(|error| Failure::Other(error.message));
            }
            Self::Http(http) => &http.next_id,
            Self::Sse(sse) => &sse.next_id,
        };
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let exchange = async {
            match self {
                Self::Http(http) => http.request(id, &message).await,
                Self::Sse(sse) => sse.request(id, &message).await.map_err(Failure::Other),
                Self::Stdio(_) => unreachable!("answered above"),
            }
        };
        tokio::select! {
            result = exchange => result,
            reason = stop => {
                let params = json!({"requestId": id, "reason": reason});
                let notify = self.notify("notifications/cancelled", params);
                let _ = tokio::time::timeout(TERMINATE_TIMEOUT, notify).await;
                Err(Failure::Other(reason))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        match self {
            Self::Stdio(rpc) => rpc.send(&message).await.map_err(|error| error.message),
            Self::Http(http) => http
                .send(&message)
                .await
                .map(drop)
                .map_err(Failure::message),
            Self::Sse(sse) => sse.peer.send(&message).await,
        }
    }

    async fn close(&self) {
        match self {
            Self::Stdio(rpc) => rpc.close().await,
            Self::Http(http) => http.terminate().await,
            Self::Sse(sse) => sse.reader.abort(),
        }
    }
}

fn string_entries(value: &Value) -> impl Iterator<Item = (String, String)> + '_ {
    let entries = value.as_object().into_iter().flatten();
    entries.filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
}

/// The result of a JSON-RPC response.
fn outcome(mut response: Value) -> Result<Value, String> {
    match &response["error"] {
        Value::Null => Ok(response["result"].take()),
        error => Err(error["message"].as_str().unwrap_or("MCP error").to_owned()),
    }
}

/// The answer a request of the server needs. Paseo offers servers nothing beyond `ping`.
fn answer(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message["method"].as_str()?;
    Some(if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
    })
}

/// An HTTP address with the headers the user configured. Requests go through `curl`, which
/// brings TLS and the proxy settings of the machine.
struct Endpoint {
    url: String,
    headers: Vec<(String, String)>,
}

impl Endpoint {
    fn new(config: &Value) -> Result<Self, String> {
        let url = config["url"].as_str().ok_or("The MCP server has no URL")?;
        Ok(Self {
            url: url.to_owned(),
            headers: string_entries(&config["headers"]).collect(),
        })
    }

    async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<HttpResponse, String> {
        let config = curl_config(method, url, &self.headers, headers, body)?;
        let mut command = Command::new("curl");
        crate::process::configure_background_command(&mut command);
        let mut child = command
            // Skips `~/.curlrc`. The rest travels on stdin, as headers can carry credentials.
            .args(["--disable", "--silent", "--show-error", "--no-buffer"])
            .args(["--include", "--location", "--globoff"])
            .args(["--suppress-connect-headers", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("Failed to run curl: {error}"))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        // A curl that failed early reports why on stderr.
        let _ = stdin.write_all(config.as_bytes()).await;
        drop(stdin);
        let stdout = child.stdout.take().expect("stdout is piped");
        HttpResponse::read(child, BufReader::new(stdout)).await
    }
}

/// The `curl --config` file of a request.
fn curl_config(
    method: &str,
    url: &str,
    configured: &[(String, String)],
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<String, String> {
    let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
    let host = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = host.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let mut lines = vec![
        format!("url = {}", quote(url)),
        "proto = \"=http,https\"".to_owned(),
        // `curl` would otherwise wait for a `100 Continue` before a long body.
        "header = \"Expect:\"".to_owned(),
    ];
    if ["127.", "localhost", "[::1]"]
        .iter()
        .any(|local| host.starts_with(local))
    {
        lines.push("noproxy = \"*\"".to_owned());
    }
    let ours = |name: &str| {
        headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    let configured = configured
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .filter(|(name, _)| !ours(name));
    for (name, value) in configured.chain(headers.iter().copied()) {
        if name.chars().chain(value.chars()).any(char::is_control) {
            return Err(format!("The MCP server's header {name:?} is not valid"));
        }
        // `curl` drops a header without a value unless a semicolon ends its name.
        let header = match value.trim() {
            "" => format!("{name};"),
            value => format!("{name}: {value}"),
        };
        lines.push(format!("header = {}", quote(&header)));
    }
    if url.chars().any(char::is_control) {
        return Err("The MCP server's URL is not valid".to_owned());
    }
    match body {
        Some(body) => lines.push(format!("data-raw = {}", quote(&body.to_string()))),
        None => lines.push(format!("request = {}", quote(method))),
    }
    Ok(lines.join("\n") + "\n")
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: BufReader<ChildStdout>,
    /// Ends the request when dropped.
    _curl: Child,
}

impl HttpResponse {
    async fn read(mut curl: Child, mut body: BufReader<ChildStdout>) -> Result<Self, String> {
        loop {
            let mut line = String::new();
            let read = body.read_line(&mut line).await.map_err(|e| e.to_string())?;
            if read == 0 {
                let mut error = String::new();
                if let Some(mut stderr) = curl.stderr.take() {
                    let _ = stderr.read_to_string(&mut error).await;
                }
                return Err(match error.trim() {
                    "" => "The MCP server sent no response".to_owned(),
                    error => error.to_owned(),
                });
            }
            let status = line
                .split_whitespace()
                .nth(1)
                .and_then(|status| status.parse().ok())
                .ok_or_else(|| format!("Malformed HTTP status line: {}", line.trim()))?;
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                let read = body.read_line(&mut line).await.map_err(|e| e.to_string())?;
                if read == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                }
            }
            // `curl` follows these and prints what comes next.
            let redirect = (300..400).contains(&status) && headers.contains_key("location");
            if status >= 200 && !redirect {
                return Ok(Self {
                    status,
                    headers,
                    body,
                    _curl: curl,
                });
            }
        }
    }

    fn is_event_stream(&self) -> bool {
        self.headers
            .get("content-type")
            .is_some_and(|kind| kind.starts_with("text/event-stream"))
    }

    async fn text(&mut self) -> Result<String, String> {
        let mut body = Vec::new();
        let read = self.body.read_to_end(&mut body).await;
        read.map_err(|error| error.to_string())?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    async fn into_success(mut self) -> Result<Self, String> {
        if self.status < 400 {
            return Ok(self);
        }
        let body = self.text().await.unwrap_or_default();
        Err(match body.trim() {
            "" => format!("The MCP server returned HTTP {}", self.status),
            body => format!("The MCP server returned HTTP {}: {body}", self.status),
        })
    }

    /// The name and data of the next server-sent event.
    async fn event(&mut self) -> Result<Option<(String, String)>, String> {
        let mut name = String::new();
        let mut data: Vec<String> = Vec::new();
        loop {
            let mut line = Vec::new();
            let read = self.body.read_until(b'\n', &mut line).await;
            if read.map_err(|error| error.to_string())? == 0 {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if data.is_empty() {
                    name.clear();
                    continue;
                }
                return Ok(Some((name, data.join("\n"))));
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => value.clone_into(&mut name),
                "data" => data.push(value.to_owned()),
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct HttpState {
    session: Option<String>,
    version: Option<String>,
}

/// The Streamable HTTP transport.
struct HttpClient {
    endpoint: Endpoint,
    next_id: AtomicU64,
    state: Mutex<HttpState>,
}

impl HttpClient {
    fn state(&self) -> std::sync::MutexGuard<'_, HttpState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn exchange(&self, method: &str, body: Option<&Value>) -> Result<HttpResponse, String> {
        let (session, version) = {
            let state = self.state();
            (state.session.clone(), state.version.clone())
        };
        let mut headers = vec![("Accept", "application/json, text/event-stream")];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        if let Some(session) = &session {
            headers.push(("Mcp-Session-Id", session));
        }
        if let Some(version) = &version {
            headers.push(("Mcp-Protocol-Version", version));
        }
        let url = &self.endpoint.url;
        self.endpoint.send(method, url, &headers, body).await
    }

    async fn send(&self, message: &Value) -> Result<HttpResponse, Failure> {
        let response = self.exchange("POST", Some(message)).await?;
        if response.status == 404 && self.state().session.is_some() {
            return Err(Failure::Expired);
        }
        Ok(response.into_success().await?)
    }

    async fn request(&self, id: u64, message: &Value) -> Result<Value, Failure> {
        let mut response = self.send(message).await?;
        if message["method"] == "initialize" {
            self.state().session = response.headers.get("mcp-session-id").cloned();
        }
        let invalid = |error: serde_json::Error| format!("Invalid MCP response: {error}");
        let unanswered = || "The MCP server did not answer the request".to_owned();
        if !response.is_event_stream() {
            let body: Value = serde_json::from_str(&response.text().await?).map_err(invalid)?;
            let reply = match body {
                Value::Array(replies) => replies.into_iter().find(|reply| reply["id"] == id),
                reply => Some(reply),
            };
            return Ok(outcome(reply.ok_or_else(unanswered)?)?);
        }
        while let Some((_, data)) = response.event().await? {
            // A stream can open with an event that has no message.
            let Ok(message) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if let Some(answer) = answer(&message) {
                self.send(&answer).await?;
            } else if message["id"] == id {
                return Ok(outcome(message)?);
            }
        }
        Err(Failure::Other(unanswered()))
    }

    /// A stateful server keeps the session until the client ends it.
    async fn terminate(&self) {
        if self.state().session.is_some() {
            let _ = tokio::time::timeout(TERMINATE_TIMEOUT, self.exchange("DELETE", None)).await;
        }
    }
}

type Waiting = Mutex<HashMap<u64, oneshot::Sender<Value>>>;

struct SsePeer {
    endpoint: Endpoint,
    /// Where the server takes messages.
    url: String,
}

impl SsePeer {
    async fn send(&self, message: &Value) -> Result<(), String> {
        let headers = [("Content-Type", "application/json")];
        let response = self
            .endpoint
            .send("POST", &self.url, &headers, Some(message));
        response.await?.into_success().await.map(drop)
    }
}

/// The older transport: one stream carries every answer.
struct SseClient {
    peer: Arc<SsePeer>,
    next_id: AtomicU64,
    waiting: Arc<Waiting>,
    reader: tokio::task::JoinHandle<()>,
}

impl SseClient {
    async fn connect(endpoint: Endpoint) -> Result<Self, String> {
        let headers = [("Accept", "text/event-stream")];
        let stream = endpoint.send("GET", &endpoint.url, &headers, None).await?;
        let mut stream = stream.into_success().await?;
        let url = loop {
            let event = stream.event().await?;
            let (name, data) = event.ok_or("The MCP server closed its event stream")?;
            if name == "endpoint" {
                break resolve_url(&endpoint.url, &data)?;
            }
        };
        let peer = Arc::new(SsePeer { endpoint, url });
        let waiting: Arc<Waiting> = Arc::default();
        let reader = tokio::spawn({
            let (peer, waiting) = (peer.clone(), waiting.clone());
            async move {
                while let Ok(Some((_, data))) = stream.event().await {
                    let Ok(message) = serde_json::from_str::<Value>(&data) else {
                        continue;
                    };
                    if let Some(answer) = answer(&message) {
                        let _ = peer.send(&answer).await;
                    } else if let Some(id) = message["id"].as_u64()
                        && let Some(waiter) = lock(&waiting).remove(&id)
                    {
                        let _ = waiter.send(message);
                    }
                }
                lock(&waiting).clear();
            }
        });
        Ok(Self {
            peer,
            next_id: AtomicU64::new(1),
            waiting,
            reader,
        })
    }

    async fn request(&self, id: u64, message: &Value) -> Result<Value, String> {
        let closed = || "The MCP server closed its event stream".to_owned();
        let (sender, answer) = oneshot::channel();
        lock(&self.waiting).insert(id, sender);
        if self.reader.is_finished() {
            return Err(closed());
        }
        self.peer.send(message).await?;
        outcome(answer.await.map_err(|_| closed())?)
    }
}

impl Drop for SseClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn lock(waiting: &Waiting) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Value>>> {
    waiting.lock().unwrap_or_else(|e| e.into_inner())
}

/// `reference` as the server at `base` means it. Messages must stay on the same server.
fn resolve_url(base: &str, reference: &str) -> Result<String, String> {
    let scheme = base
        .find("://")
        .ok_or("The MCP server's URL is not valid")?
        + 3;
    let origin_end = base[scheme..]
        .find(['/', '?', '#'])
        .map_or(base.len(), |at| scheme + at);
    let origin = &base[..origin_end];
    if reference.contains("://") {
        let rest = reference.strip_prefix(origin);
        return match rest {
            Some(rest) if rest.is_empty() || rest.starts_with(['/', '?']) => {
                Ok(reference.to_owned())
            }
            _ => Err(format!(
                "The MCP server's endpoint is on another server: {reference}"
            )),
        };
    }
    if reference.starts_with('/') {
        return Ok(format!("{origin}{reference}"));
    }
    let path = base[origin_end..].split(['?', '#']).next().unwrap_or("");
    let directory = path.rfind('/').map_or("/", |at| &path[..=at]);
    Ok(format!("{origin}{directory}{reference}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_keep_configured_headers_and_quote_what_curl_reads() {
        let configured = [
            ("X-Key".to_owned(), "a\"b\\c".to_owned()),
            ("accept".to_owned(), "text/plain".to_owned()),
            ("X-Empty".to_owned(), String::new()),
        ];
        let config = curl_config(
            "POST",
            "http://127.0.0.1:1/mcp",
            &configured,
            &[("Accept", "application/json")],
            Some(&json!({"text": "say \"hi\""})),
        )
        .unwrap();
        assert_eq!(
            config.lines().collect::<Vec<_>>(),
            [
                r#"url = "http://127.0.0.1:1/mcp""#,
                r#"proto = "=http,https""#,
                r#"header = "Expect:""#,
                r#"noproxy = "*""#,
                r#"header = "X-Key: a\"b\\c""#,
                r#"header = "X-Empty;""#,
                r#"header = "Accept: application/json""#,
                r#"data-raw = "{\"text\":\"say \\\"hi\\\"\"}""#,
            ]
        );
        let split = [("X".to_owned(), "a\r\nb".to_owned())];
        assert!(curl_config("GET", "https://x", &split, &[], None).is_err());
    }

    #[test]
    fn message_endpoints_stay_on_the_server() {
        let resolve = |reference| resolve_url("https://x.example/mcp/sse?a=1", reference);
        assert_eq!(
            resolve("/messages?id=1").unwrap(),
            "https://x.example/messages?id=1"
        );
        assert_eq!(
            resolve("messages").unwrap(),
            "https://x.example/mcp/messages"
        );
        let absolute = "https://x.example/messages";
        assert_eq!(resolve(absolute).unwrap(), absolute);
        assert!(resolve("https://x.example.org/messages").is_err());
    }
}
