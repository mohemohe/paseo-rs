//! OpenCode HTTP + SSE backend (supporting both v1 and v2 APIs).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentModelDefinition, AgentPermissionResponse,
    AgentSelectOption, AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, CompactionTrigger,
    TodoItem, ToolCallDetail, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpSocket, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;
use crate::{ChildHistoryEntry, ProviderImageStore};

use super::common::{
    STOP_PROBE_TIMEOUT, base64_encode, compaction_item, default_provider_capabilities,
    drain_into_buffer, extract_prompt_parts, is_paseo_mcp, mode_changed, new_id, reasoning_item,
    timeline_event, todo_item, tool_call_item, turn_canceled, turn_completed, turn_failed,
    turn_started,
};
use super::import::user_message;
use super::manifest::{
    AUTO_ACCEPT, OPENCODE_MODES, ResolvedProviderConfig, apply_merged_env, auto_accept,
};
use super::session::{ProviderCatalogData, ProviderLaunchSpec, StoredPrompt, wrapped_command};
use super::stream::{StreamedText, assistant_chunk};

mod commands;
mod follow;
pub(super) mod import;
mod options;
pub use options::read_legacy_mode;
mod requests;
mod subagents;
pub(super) mod v2;

use follow::Follower;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// A command runs a whole turn.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenCodeApiVersion {
    V1,
    V2,
}

#[derive(Clone)]
struct HttpTarget {
    host: String,
    port: u16,
    base_path: String,
    basic_auth: Option<String>,
}

impl HttpTarget {
    fn from_url(url: &str, password: Option<&str>) -> Result<Self, String> {
        let stripped = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("Unsupported OpenCode server URL (expected http://): {url}"))?;
        let (host_port, path) = match stripped.split_once('/') {
            Some((hp, rest)) => (hp, format!("/{}", rest.trim_end_matches('/'))),
            None => (stripped, String::new()),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (
                h.to_owned(),
                p.parse::<u16>()
                    .map_err(|_| format!("Invalid port in OpenCode URL: {url}"))?,
            ),
            None => (host_port.to_owned(), 80),
        };
        let basic_auth = password
            .filter(|p| !p.is_empty())
            .map(|p| base64_encode(format!("opencode:{p}").as_bytes()));
        Ok(Self {
            host,
            port,
            base_path: if path == "/" { String::new() } else { path },
            basic_auth,
        })
    }

    async fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (status, text) = self.request_raw(method, path, body, timeout).await?;
        if status >= 400 {
            return Err(format!(
                "OpenCode {method} {path} returned HTTP {status}: {text}"
            ));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("Invalid JSON from OpenCode {path}: {e}"))
    }

    async fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<(u16, String), String> {
        let addr = format!("{}:{}", self.host, self.port);
        let full_path = format!("{}{path}", self.base_path);
        let payload = body
            .map(|v| serde_json::to_vec(v).map_err(|e| e.to_string()))
            .transpose()?
            .unwrap_or_default();

        let fut = async {
            let mut stream = TcpStream::connect(&addr)
                .await
                .map_err(|e| format!("Failed to connect to OpenCode at {addr}: {e}"))?;
            let mut req = format!(
                "{method} {full_path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n"
            );
            if let Some(auth) = &self.basic_auth {
                req.push_str(&format!("Authorization: Basic {auth}\r\n"));
            }
            if !payload.is_empty() {
                req.push_str("Content-Type: application/json\r\n");
            }
            if method != "GET" {
                req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
            }
            req.push_str("\r\n");
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            if !payload.is_empty() {
                stream
                    .write_all(&payload)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            stream.flush().await.map_err(|e| e.to_string())?;

            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader
                .read_line(&mut status_line)
                .await
                .map_err(|e| e.to_string())?;
            let status = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| format!("Malformed HTTP status line: {}", status_line.trim()))?;

            let (content_length, chunked) = read_headers(&mut reader).await?;
            let body_bytes = if status == 204 {
                Vec::new()
            } else if chunked {
                read_chunked_body(&mut reader).await?
            } else if let Some(len) = content_length {
                let mut buf = vec![0u8; len];
                reader
                    .read_exact(&mut buf)
                    .await
                    .map_err(|e| e.to_string())?;
                buf
            } else {
                let mut buf = Vec::new();
                reader
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| e.to_string())?;
                buf
            };
            Ok((status, String::from_utf8_lossy(&body_bytes).into_owned()))
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("OpenCode HTTP {method} {path} timed out"))?
    }

    fn is_local(&self) -> bool {
        let host = self.host.trim_matches(['[', ']']);
        // Only an address of this machine can be bound.
        host == "localhost"
            || host
                .parse::<IpAddr>()
                .is_ok_and(|address| UdpSocket::bind((address, 0)).is_ok())
    }

    /// Whether nothing listens there any more.
    async fn refuses(&self) -> bool {
        let connected = TcpStream::connect(format!("{}:{}", self.host, self.port)).await;
        connected.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
    }

    async fn connect_sse(&self, path: &str) -> Result<EventStream, String> {
        let addr = format!("{}:{}", self.host, self.port);
        let full_path = format!("{}{path}", self.base_path);
        let mut stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| format!("Failed to connect OpenCode SSE at {addr}: {e}"))?;
        let mut req = format!(
            "GET {full_path} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\n"
        );
        if let Some(auth) = &self.basic_auth {
            req.push_str(&format!("Authorization: Basic {auth}\r\n"));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .map_err(|e| e.to_string())?;
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(500);
        if status >= 400 {
            return Err(format!("OpenCode SSE {path} returned HTTP {status}"));
        }
        let (_, chunked) = read_headers(&mut reader).await?;
        Ok(EventStream {
            reader,
            chunked,
            left: 0,
        })
    }
}

/// The length of the body, and whether it comes in chunks.
async fn read_headers<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<(Option<usize>, bool), String> {
    let (mut length, mut chunked) = (None, false);
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await;
        if read.map_err(|e| e.to_string())? == 0 || line.trim_end().is_empty() {
            return Ok((length, chunked));
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok();
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        }
    }
}

/// The server-sent events of a response.
struct EventStream<R = BufReader<TcpStream>> {
    reader: R,
    chunked: bool,
    /// What is left of the current chunk.
    left: usize,
}

impl<R: AsyncBufReadExt + Unpin> EventStream<R> {
    /// The next line with its end, or `None` when the stream ended. A chunk can end anywhere.
    async fn line(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            if self.chunked && self.left == 0 {
                let mut size = String::new();
                while size.trim().is_empty() {
                    size.clear();
                    if self.reader.read_line(&mut size).await.ok()? == 0 {
                        return None;
                    }
                }
                let size = size.split(';').next()?.trim();
                self.left = usize::from_str_radix(size, 16).ok().filter(|n| *n > 0)?;
            }
            let buffer = self.reader.fill_buf().await.ok()?;
            if buffer.is_empty() {
                return None;
            }
            let within = if self.chunked { self.left } else { usize::MAX };
            let buffer = &buffer[..buffer.len().min(within)];
            let end = buffer.iter().position(|byte| *byte == b'\n');
            let taken = end.map_or(buffer.len(), |end| end + 1);
            line.extend_from_slice(&buffer[..taken]);
            self.reader.consume(taken);
            self.left = self.left.saturating_sub(taken);
            if end.is_some() {
                return Some(line);
            }
        }
    }

    /// The next event, or `None` when the stream ended or was quiet for `idle`.
    async fn next(&mut self, idle: Duration) -> Option<Value> {
        let mut data = String::new();
        loop {
            let line = tokio::time::timeout(idle, self.line()).await.ok()??;
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(rest) = line.strip_prefix("data:") {
                data.push_str(rest.trim_start());
                data.push('\n');
            } else if line.is_empty()
                && let Ok(event) = serde_json::from_str(std::mem::take(&mut data).trim())
            {
                return Some(event);
            }
        }
    }
}

async fn read_chunked_body<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| format!("Invalid HTTP chunk size: {hex}"))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader
            .read_exact(&mut chunk)
            .await
            .map_err(|e| e.to_string())?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf).await;
    }
    Ok(out)
}

/// An OpenCode server, which only stops with the session when Paseo started it.
pub(super) struct Server {
    target: HttpTarget,
    version: OpenCodeApiVersion,
    child: Option<Child>,
    /// The service that OpenCode runs in the background for the user.
    service: bool,
    /// What a server that Paseo started for an agent loads.
    plugin: Option<v2::service::Plugin>,
}

const SERVER_URL_ENV: [&str; 2] = ["PASEO_OPENCODE_SERVER_URL", "OPENCODE_SERVER_URL"];

/// The first of the variables that is set for the provider or the daemon.
fn server_env<const N: usize>(env: &BTreeMap<String, String>, keys: [&str; N]) -> Option<String> {
    let value = |key: &str| env.get(key).cloned().or_else(|| std::env::var(key).ok());
    keys.into_iter()
        .filter_map(value)
        .find(|value| !value.trim().is_empty())
}

impl Server {
    pub(super) async fn for_session(spec: &ProviderLaunchSpec) -> Result<Self, String> {
        let mut command = vec![spec.executable.to_string_lossy().into_owned()];
        command.extend(spec.args.clone());
        let id = &spec.provider_id;
        let wrap = Some(spec.launch_wrap.as_slice());
        Self::open(id, &command, &spec.env, &spec.cwd, wrap).await
    }

    /// A server to read from: the service of the user, or else one that stops afterwards.
    async fn for_provider(
        provider: &ResolvedProviderConfig,
        cwd: &std::path::Path,
    ) -> Result<Self, String> {
        let env = &provider.env;
        if provider.opencode_service
            && let Some(service) = v2::service::connect(env, cwd, [2, 0, 10]).await
        {
            return Ok(service);
        }
        Self::open(&provider.id, &provider.command, env, cwd, None).await
    }

    /// `wrap` is what an agent runs behind, and `None` for a server without an agent.
    async fn open(
        provider_id: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
        cwd: &std::path::Path,
        wrap: Option<&[String]>,
    ) -> Result<Self, String> {
        let agent = wrap.is_some();
        let wrap = wrap.unwrap_or_default();
        let password = server_env(
            env,
            ["PASEO_OPENCODE_SERVER_PASSWORD", "OPENCODE_SERVER_PASSWORD"],
        );
        if let Some(url) = server_env(env, SERVER_URL_ENV) {
            if !wrap.is_empty() {
                return Err(format!(
                    "Provider '{provider_id}' cannot run a session behind a launch wrap: OPENCODE_SERVER_URL names a server that is already running"
                ));
            }
            let target = HttpTarget::from_url(url.trim(), password.as_deref())?;
            let version = detect_api_version(&target).await?;
            return Ok(Self {
                target,
                version,
                child: None,
                service: false,
                plugin: None,
            });
        }

        let program = command
            .first()
            .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
        let args = command.get(1..).unwrap_or(&[]);
        let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
        let probed = super::manifest::probe_cli_version(&executable, args, env).await;
        let version = match probed.ok().as_deref().and_then(version_numbers) {
            Some(numbers) => api_version(numbers)?,
            None => OpenCodeApiVersion::V1,
        };

        let password = match version {
            OpenCodeApiVersion::V1 => password,
            OpenCodeApiVersion::V2 => Some(new_id()),
        };
        let plugin = if agent && version == OpenCodeApiVersion::V2 {
            let plugin = v2::service::Plugin::prepare(env).await;
            // An agent works without the plugin, but not with structured answers.
            let plugin = plugin.inspect_err(|error| {
                eprintln!("OpenCode runs without the Paseo plugin: {error}");
            });
            // The program that wraps OpenCode may keep it from reading temporary files.
            plugin
                .ok()
                .filter(|plugin| wrap.is_empty() || plugin.env().is_none())
        } else {
            None
        };
        let (executable, args) = wrapped_command(wrap, executable, args);
        let mut attempts = 3;
        let (port, child) = loop {
            let port = free_port().map_err(|e| format!("Failed to allocate OpenCode port: {e}"))?;
            let mut cmd = Command::new(&executable);
            crate::process::configure_background_command(&mut cmd);
            cmd.args(&args)
                .args([
                    "serve",
                    "--hostname",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                ])
                .current_dir(cwd)
                .stdin(Stdio::null())
                // Nothing reads them, and a full pipe would stop the server.
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            apply_merged_env(&mut cmd, env);
            if version == OpenCodeApiVersion::V2
                && let Some(password) = &password
            {
                cmd.env("OPENCODE_PASSWORD", password);
            }
            if let Some((key, value)) = plugin.as_ref().and_then(v2::service::Plugin::env) {
                cmd.env(key, value);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("Failed to spawn OpenCode serve: {e}"))?;
            attempts -= 1;
            match wait_for_port(&mut child, port).await? {
                None => break (port, child),
                // Something else may have taken the port.
                Some(_) if attempts > 0 => {}
                Some(status) => {
                    return Err(format!("OpenCode serve exited early with {status}"));
                }
            }
        };
        let url = format!("http://127.0.0.1:{port}");
        let target = HttpTarget::from_url(&url, password.as_deref())?;

        Ok(Self {
            target,
            version,
            child: Some(child),
            service: false,
            plugin,
        })
    }

    /// Whether the server speaks the API of OpenCode 2.
    pub(super) fn is_v2(&self) -> bool {
        self.version == OpenCodeApiVersion::V2
    }

    async fn close(self) {
        stop(self.child).await;
    }
}

async fn stop(child: Option<Child>) {
    if let Some(mut child) = child {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
}

/// The version in a line such as `2.0.10` or `opencode v2.0.10-beta`.
fn version_numbers(line: &str) -> Option<[u32; 3]> {
    line.split_whitespace().find_map(|word| {
        let mut numbers = word.trim_start_matches('v').splitn(3, '.').map(|part| {
            let digits = part.split(|c: char| !c.is_ascii_digit()).next()?;
            digits.parse().ok()
        });
        Some([numbers.next()??, numbers.next()??, numbers.next()??])
    })
}

/// Earlier releases of OpenCode 2 have another API.
fn api_version(numbers: [u32; 3]) -> Result<OpenCodeApiVersion, String> {
    match numbers {
        [..2, ..] => Ok(OpenCodeApiVersion::V1),
        numbers if numbers < [2, 0, 10] => {
            let [major, minor, patch] = numbers;
            Err(format!(
                "OpenCode {major}.{minor}.{patch} is not supported. Update to OpenCode 2.0.10 or later."
            ))
        }
        _ => Ok(OpenCodeApiVersion::V2),
    }
}
/// A port that nothing uses. The socket never listens: a process that another task forks holds it
/// until its program runs, and would take the connections that are meant for the server.
fn free_port() -> std::io::Result<u16> {
    let socket = TcpSocket::new_v4()?;
    socket.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
    Ok(socket.local_addr()?.port())
}

/// Waits until the server accepts connections, or returns how it exited.
async fn wait_for_port(child: &mut Child, port: u16) -> Result<Option<ExitStatus>, String> {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Ok(Some(status));
        }
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return Ok(None);
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err("Timed out waiting for OpenCode serve to listen".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn detect_api_version(target: &HttpTarget) -> Result<OpenCodeApiVersion, String> {
    let info = target
        .request_json("GET", "/api/info", None, Duration::from_secs(5))
        .await
        .unwrap_or_default();
    let numbers = info["version"].as_str().and_then(version_numbers);
    numbers.map_or(Ok(OpenCodeApiVersion::V1), api_version)
}

/// Upstream `configureMcpServers`. OpenCode offers a server to every session of the directory, so
/// only an OpenCode server of the agent's own takes them.
async fn register_mcp_servers(server: &Server, spec: &ProviderLaunchSpec) -> Result<(), String> {
    let target = &server.target;
    let path = format!("/mcp?directory={}", url_encode(&spec.cwd.to_string_lossy()));
    if server.child.is_none() {
        return refuse_mcp_servers(spec);
    }
    for (name, config) in &spec.mcp_servers {
        let paseo = is_paseo_mcp(config);
        let body = json!({ "name": name, "config": opencode_mcp_config(config) });
        let error = match target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await
        {
            Ok(status) if status[name]["status"] == "failed" => status[name]["error"]
                .as_str()
                .unwrap_or("OpenCode reported that the server failed")
                .to_owned(),
            Ok(_) => continue,
            Err(error) => error,
        };
        let normalized = error.to_lowercase();
        if ["already", "exists", "connected"]
            .iter()
            .any(|token| normalized.contains(token))
        {
            continue;
        }
        // An agent still works without Paseo's own tools.
        if !paseo {
            return Err(format!(
                "Failed to add OpenCode MCP server '{name}': {error}"
            ));
        }
        eprintln!("OpenCode did not accept Paseo's MCP server: {error}");
    }
    Ok(())
}

/// A server that others use too must not offer them the MCP servers of the agent.
fn refuse_mcp_servers(spec: &ProviderLaunchSpec) -> Result<(), String> {
    if spec.mcp_servers.values().all(is_paseo_mcp) {
        return Ok(());
    }
    Err("MCP servers cannot be added to the shared server in OPENCODE_SERVER_URL".to_owned())
}

/// Upstream `toOpenCodeMcpConfig`.
fn opencode_mcp_config(config: &Value) -> Value {
    let mut output = json!({ "enabled": true });
    if config["type"] == "stdio" {
        let command: Vec<_> = std::iter::once(&config["command"])
            .chain(config["args"].as_array().into_iter().flatten())
            .collect();
        output["type"] = json!("local");
        output["command"] = json!(command);
        if let Some(env) = config.get("env") {
            output["environment"] = env.clone();
        }
    } else {
        output["type"] = json!("remote");
        output["url"] = config["url"].clone();
        if let Some(headers) = config.get("headers") {
            output["headers"] = headers.clone();
        }
    }
    output
}

struct OpenCodeSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    model: Option<String>,
    mode_id: Option<String>,
    thinking_option_id: Option<String>,
    system_prompt: Option<String>,
    active_turn_id: Option<String>,
    /// The message that started the turn.
    prompt_id: Option<String>,
    /// An error ended the turn before its run ended, so an idle session is no news yet.
    run_ends: bool,
    auto_accept: bool,
    commands: Vec<AgentSlashCommand>,
    parts: Parts,
    subagents: subagents::Subagents,
    requests: requests::Requests,
    images: Option<ProviderImageStore>,
}

/// The message parts of one session.
#[derive(Default)]
struct Parts {
    /// The text sent for each unfinished part.
    texts: StreamedText,
    /// Finished text parts, which OpenCode can report again.
    closed: HashSet<String>,
    reasoning: HashSet<String>,
    user_messages: HashSet<String>,
    /// The prompts that Paseo sent, and shows itself.
    own_prompts: HashSet<String>,
    /// The summaries of compactions, which are no part of the conversation.
    summaries: HashSet<String>,
    /// The user asked for a compaction, so the next answer is its summary.
    compacting: bool,
}

/// Live OpenCode HTTP + SSE agent session.
pub struct OpenCodeAgentSession {
    provider_id: String,
    cwd: String,
    /// What the agent may do whatever its mode says.
    rules: Vec<Value>,
    target: HttpTarget,
    child: Arc<Mutex<Option<Child>>>,
    shared: Arc<Mutex<OpenCodeSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    events_tx: mpsc::UnboundedSender<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    sse_task: Option<tokio::task::JoinHandle<()>>,
    child_history: Option<mpsc::UnboundedReceiver<Vec<ChildHistoryEntry>>>,
    capabilities: AgentCapabilityFlags,
}

impl OpenCodeAgentSession {
    pub(super) async fn start(spec: ProviderLaunchSpec, server: Server) -> Result<Self, String> {
        register_mcp_servers(&server, &spec).await?;
        let Server { target, child, .. } = server;

        let cwd = spec.cwd.to_string_lossy().into_owned();
        let rules = options::permission_rules(&spec, |server, tool| format!("{server}_{tool}"));
        let rules = options::to_v1(rules);
        let session_id = if let Some(resume_id) = spec.resume_session_id.as_deref() {
            let session = target
                .request_json("GET", &format!("/session/{resume_id}"), None, HTTP_TIMEOUT)
                .await
                .map_err(|e| format!("OpenCode resume failed: {e}"))?;
            options::sync_rules(&target, &session, &cwd, spec.mode_id.as_deref(), &rules).await?;
            resume_id.to_owned()
        } else {
            let path = format!("/session?directory={}", url_encode(&cwd));
            let mut body = json!({});
            if !rules.is_empty() {
                body["permission"] = json!(rules);
            }
            let created = target
                .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
                .await
                .map_err(|e| format!("OpenCode session create failed: {e}"))?;
            created["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "OpenCode session create response missing id".to_owned())?
        };

        let listed = commands::list(&target, &cwd).await;
        let commands = listed.unwrap_or_else(|error| {
            eprintln!("{error}");
            commands::builtin()
        });

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(OpenCodeSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(session_id.clone()),
            },
            session_id: Some(session_id.clone()),
            model: spec.model.clone(),
            mode_id: spec.mode_id.clone(),
            thinking_option_id: spec.thinking_option_id.clone(),
            system_prompt: spec.system_prompt.clone(),
            active_turn_id: None,
            prompt_id: None,
            run_ends: false,
            auto_accept: auto_accept(&spec.provider_options),
            commands,
            parts: Parts::default(),
            subagents: subagents::Subagents::default(),
            requests: requests::Requests::new(spec.mcp_servers.keys().cloned().collect()),
            images: None,
        }));

        // The first prompt has to find the stream open, or its events are lost.
        let stream = Follower::connect(&target).await?;
        let child = Arc::new(Mutex::new(child));
        let follower = Follower {
            target: target.clone(),
            provider: spec.provider_id.clone(),
            session: session_id.clone(),
            cwd,
            child: child.clone(),
            shared: shared.clone(),
            events: events_tx.clone(),
        };
        let sse_task = tokio::spawn(follower.run(stream));
        let child_history = spec.resume_session_id.is_some().then(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let (target, shared) = (target.clone(), shared.clone());
            let provider = spec.provider_id.clone();
            let cwd = spec.cwd.to_string_lossy().into_owned();
            tokio::spawn(async move {
                let restored = restore_subagents(&target, &provider, &session_id, &cwd, &shared);
                match restored.await {
                    Ok(history) => {
                        let _ = tx.send(history);
                    }
                    Err(error) => eprintln!("OpenCode did not list the subagents: {error}"),
                }
            });
            rx
        });

        Ok(Self {
            provider_id: spec.provider_id,
            cwd: spec.cwd.to_string_lossy().into_owned(),
            rules,
            target,
            child,
            shared,
            events_rx,
            events_tx,
            event_buf: VecDeque::new(),
            sse_task: Some(sse_task),
            child_history,
            capabilities: AgentCapabilityFlags {
                supports_rewind_both: true,
                ..default_provider_capabilities()
            },
        })
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_state
            .clone()
    }

    pub fn session_id(&self) -> Option<String> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone()
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        self.capabilities.clone()
    }

    pub fn received_event_count(&mut self) -> usize {
        drain_into_buffer(&mut self.events_rx, &mut self.event_buf);
        self.event_buf.len()
    }

    pub fn try_next_event(&mut self) -> Option<AgentStreamEvent> {
        drain_into_buffer(&mut self.events_rx, &mut self.event_buf);
        self.event_buf.pop_front()
    }

    pub async fn next_event(&mut self) -> Option<AgentStreamEvent> {
        if let Some(ev) = self.event_buf.pop_front() {
            return Some(ev);
        }
        self.events_rx.recv().await
    }

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        self.send_turn(input, None).await
    }

    /// `schema` is the JSON schema of the final answer.
    pub(super) async fn send_turn(
        &mut self,
        input: ClaudePromptInput,
        schema: Option<&Value>,
    ) -> Result<String, ClaudeError> {
        let (session_id, mut body) = self.prompt_body(&input)?;
        let turn_id = new_id();
        let message_id = new_message_id();
        body["messageID"] = json!(message_id);
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.prompt_id = Some(message_id.clone());
            st.parts.own_prompts.insert(message_id.clone());
            st.parts.compacting = false;
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        let _ = self
            .events_tx
            .send(turn_started(&self.provider_id, Some(turn_id.clone())));

        if let Some((name, args)) = self.command(&input).await {
            self.run_command(&session_id, name, args, &body, &turn_id);
            return Ok(turn_id);
        }
        if let Some(schema) = schema {
            body["format"] = json!({ "type": "json_schema", "schema": schema });
        }
        let path = format!("/session/{session_id}/prompt_async");
        if let Err(err) = self
            .target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = None;
            st.process_state = ClaudeProcessState::Ready {
                session_id: st.session_id.clone(),
            };
            return Err(ClaudeError::Unsupported {
                feature: "send_prompt",
                reason: err,
            });
        }
        Ok(turn_id)
    }

    /// The command that the prompt runs, if OpenCode has it.
    async fn command<'a>(&self, input: &'a ClaudePromptInput) -> Option<(&'a str, &'a str)> {
        let (name, args) = commands::parse(input)?;
        let listed = commands::list(&self.target, &self.cwd).await;
        let commands = listed.unwrap_or_else(|error| {
            eprintln!("{error}");
            commands::builtin()
        });
        let found = commands.iter().any(|command| command.name == name);
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commands = commands;
        found.then_some((name, args))
    }

    /// OpenCode answers when the command is done. Its events tell of the turn until then.
    fn run_command(&self, session: &str, name: &str, args: &str, prompt: &Value, turn: &str) {
        let query = format!("?directory={}", url_encode(&self.cwd));
        let session = url_encode(session);
        let state = || self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let (path, body) = if matches!(name, "compact" | "summarize") {
            {
                let mut st = state();
                st.prompt_id = None;
                st.parts.compacting = true;
            }
            let model = prompt.get("model").cloned();
            let body = model.unwrap_or_else(|| json!({}));
            (format!("/session/{session}/summarize{query}"), body)
        } else {
            let mut body = json!({"command": name, "arguments": args});
            for key in ["messageID", "agent", "variant"] {
                if let Some(value) = prompt.get(key) {
                    body[key] = value.clone();
                }
            }
            if let Some(model) = &state().model {
                body["model"] = json!(model);
            }
            (format!("/session/{session}/command{query}"), body)
        };
        let (target, shared) = (self.target.clone(), self.shared.clone());
        let (events, provider) = (self.events_tx.clone(), self.provider_id.clone());
        let turn = turn.to_owned();
        tokio::spawn(async move {
            let sent = target.request_raw("POST", &path, Some(&body), COMMAND_TIMEOUT);
            let error = match sent.await {
                Ok((status, _)) if status < 400 => return,
                Ok((status, text)) => format!("OpenCode returned HTTP {status}: {text}"),
                Err(error) => error,
            };
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if st.active_turn_id.as_ref() == Some(&turn) {
                st.active_turn_id = None;
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.session_id.clone(),
                };
                let _ = events.send(turn_failed(&provider, Some(turn), error, None));
            }
        });
    }

    /// The session, and what it takes for a prompt.
    fn prompt_body(&self, input: &ClaudePromptInput) -> Result<(String, Value), ClaudeError> {
        let (session_id, model, mode_id, thinking, sys_prompt) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let sid = st
                .session_id
                .clone()
                .ok_or_else(|| ClaudeError::InvalidState {
                    expected: "active OpenCode session",
                    actual: "missing session_id".to_owned(),
                })?;
            (
                sid,
                st.model.clone(),
                st.mode_id.clone(),
                st.thinking_option_id.clone(),
                st.system_prompt.clone(),
            )
        };
        let (text, images) = extract_prompt_parts(input);
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(json!({ "type": "text", "text": text }));
        }
        for (mime_type, data) in images {
            parts.push(json!({
                "type": "file",
                "mime": mime_type,
                "url": format!("data:{mime_type};base64,{data}"),
            }));
        }

        let mut body = json!({ "parts": parts });
        if let Some(model_str) = model.as_deref()
            && let Some((provider_id, model_id)) = model_str.split_once('/')
        {
            body["model"] = json!({
                "providerID": provider_id,
                "modelID": model_id,
            });
        }
        if let Some(agent) = mode_id.filter(|m| !m.is_empty()) {
            body["agent"] = Value::String(agent);
        }
        if let Some(variant) = thinking.filter(|t| !t.is_empty() && t != "default") {
            body["variant"] = Value::String(variant);
        }
        if let Some(sys) = sys_prompt.filter(|s| !s.is_empty()) {
            body["system"] = Value::String(sys);
        }
        Ok((session_id, body))
    }

    /// Adds the prompt to the running turn, which goes on with it after its current step.
    /// Commands are turns of their own.
    pub async fn steer(&mut self, input: &ClaudePromptInput) -> Result<String, ClaudeError> {
        if self.command(input).await.is_some() {
            return Err(ClaudeError::CannotSteer {
                reason: "OpenCode runs this in a turn of its own".to_owned(),
            });
        }
        // The turn can end while the commands are read.
        if self.can_stop_runtime() {
            return Err(ClaudeError::CannotSteer {
                reason: "OpenCode has no running turn".to_owned(),
            });
        }
        let (session_id, mut body) = self.prompt_body(input)?;
        let message_id = new_message_id();
        body["messageID"] = json!(message_id);
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .parts
            .own_prompts
            .insert(message_id);
        let path = format!("/session/{session_id}/prompt_async");
        let sent = self
            .target
            .request_raw("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await;
        let reason = match sent {
            Ok((status, _)) if status < 400 => return Ok(new_id()),
            Ok((404, reason)) => return Err(ClaudeError::CannotSteer { reason }),
            Ok((status, text)) => format!("OpenCode returned HTTP {status}: {text}"),
            Err(error) => error,
        };
        Err(ClaudeError::Unsupported {
            feature: "steer",
            reason,
        })
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.images = Some(store);
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let Some(session_id) = self.session_id() else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let path = format!("/session/{session_id}/abort");
        let _ = self
            .target
            .request_json("POST", &path, Some(&json!({})), Duration::from_secs(10))
            .await;
        Ok(ClaudeInterruptReceipt::default())
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        let root = self.session_id();
        let state = || self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let reply = {
            let st = state();
            let cwd = |session: &str| st.subagents.cwd(session).unwrap_or(&self.cwd);
            st.requests.reply(request_id, root, cwd, &response)
        };
        let (path, body) = reply.ok_or_else(|| ClaudeError::InvalidState {
            expected: "active OpenCode session",
            actual: "missing session_id".to_owned(),
        })?;
        self.target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await
            .map(|_| {
                state().requests.settle(request_id);
            })
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e,
            })
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let session = self.session_id().unwrap_or_default();
        let path = format!("/session/{session}");
        let read = self.target.request_json("GET", &path, None, HTTP_TIMEOUT);
        let synced = match read.await {
            Ok(session) => {
                let (cwd, rules) = (&self.cwd, &self.rules);
                options::sync_rules(&self.target, &session, cwd, Some(mode_id), rules).await
            }
            Err(error) => Err(error),
        };
        synced.map_err(|reason| ClaudeError::Unsupported {
            feature: "set_mode",
            reason,
        })?;
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode_id = Some(mode_id.to_owned());
        let _ = self.events_tx.send(mode_changed(
            &self.provider_id,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).model = model.map(str::to_owned);
        Ok(())
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_option_id = thinking.map(str::to_owned);
        Ok(())
    }

    pub fn apply_options(&mut self, patch: &BTreeMap<String, Value>) {
        if patch.contains_key(AUTO_ACCEPT) {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.auto_accept = auto_accept(patch);
        }
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.commands.clone()
    }

    pub fn take_child_history(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<Vec<ChildHistoryEntry>>> {
        self.child_history.take()
    }

    pub fn can_stop_runtime(&self) -> bool {
        !matches!(self.process_state(), ClaudeProcessState::InTurn { .. })
    }

    /// Whether neither the session nor a subagent of it still works or keeps a terminal open.
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        self.can_stop_runtime() && self.family_is_idle().await.unwrap_or(false)
    }

    /// `None` when the server does not answer as expected.
    async fn family_is_idle(&self) -> Option<bool> {
        let get = async |path: String| {
            self.target
                .request_json("GET", &path, None, STOP_PROBE_TIMEOUT)
                .await
                .ok()
        };
        let mut pending = vec![(self.session_id()?, self.cwd.clone())];
        let (mut sessions, mut directories) = (HashSet::new(), HashSet::new());
        while let Some((session, directory)) = pending.pop() {
            if !sessions.insert(session.clone()) {
                continue;
            }
            let query = format!("?directory={}", url_encode(&directory));
            if directories.insert(directory.clone()) {
                let statuses = get(format!("/session/status{query}")).await?;
                let mut statuses = statuses.as_object()?.values();
                if statuses.any(|status| status["type"] != "idle") {
                    return Some(false);
                }
                let terminals = get(format!("/pty{query}")).await?;
                let mut terminals = terminals.as_array()?.iter();
                if terminals.any(|terminal| terminal["status"] == "running") {
                    return Some(false);
                }
            }
            let children =
                get(format!("/session/{}/children{query}", url_encode(&session))).await?;
            for child in children.as_array()? {
                let directory = child["directory"].as_str().unwrap_or(&directory);
                pending.push((child["id"].as_str()?.to_owned(), directory.to_owned()));
            }
        }
        Some(true)
    }

    /// The prompts of the session in order.
    pub async fn stored_prompts(&self) -> Result<Vec<StoredPrompt>, String> {
        let id = self.session_id().ok_or("OpenCode session is not ready")?;
        let path = format!("/session/{}", url_encode(&id));
        let query = format!("?directory={}", url_encode(&self.cwd));
        let get = async |path: String| {
            self.target
                .request_json("GET", &path, None, HTTP_TIMEOUT)
                .await
        };
        let session = get(format!("{path}{query}")).await?;
        let messages = get(format!("{path}/message{query}")).await?;
        let messages = import::active_messages(&session, &messages);
        let prompts = messages.into_iter().filter_map(|message| {
            let info = &message["info"];
            let text = import::prompt_text(message);
            let sent = info["role"] == "user" && import::is_prompt(message, &text);
            sent.then_some(())?;
            Some(StoredPrompt {
                id: info["id"].as_str()?.to_owned(),
                turn_id: None,
                text,
            })
        });
        Ok(prompts.collect())
    }

    /// Takes the conversation and the files back to before the prompt.
    pub async fn rewind(&mut self, message_id: &str) -> ClaudeRewindOutcome {
        let Some(id) = self.session_id() else {
            return ClaudeRewindOutcome::NotApplied("OpenCode session is not ready".to_owned());
        };
        let query = url_encode(&self.cwd);
        let path = format!("/session/{}/revert?directory={query}", url_encode(&id));
        let body = json!({ "messageID": message_id });
        let answer = self
            .target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await;
        match answer {
            Ok(_) => ClaudeRewindOutcome::Applied {
                cut: ClaudeRewindCut::AtTarget,
                new_session_id: id,
            },
            // A rejected revert may still have moved the session.
            Err(error) => ClaudeRewindOutcome::Unknown(error),
        }
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_state = ClaudeProcessState::Closing;
        if let Some(task) = self.sse_task.take() {
            task.abort();
        }
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        stop(child).await;
        Ok(())
    }

    pub fn take_usage_observations(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<ObservedUsageWindow>> {
        None
    }
}

/// Discover models and modes from OpenCode (v1 or v2).
pub async fn discover_opencode_catalog(
    provider: &ResolvedProviderConfig,
    cwd: Option<&std::path::Path>,
) -> Result<ProviderCatalogData, String> {
    // A workspace can have models and agents of its own.
    let cwd = super::catalog_directory(cwd);
    let server = Server::for_provider(provider, &cwd).await?;
    let result = if server.is_v2() {
        v2::catalog(&provider.id, &server, &cwd).await
    } else {
        v1_catalog(&provider.id, &server.target, &cwd).await
    };
    server.close().await;
    let (models, modes) = result?;
    let defaults = || OPENCODE_MODES.iter().map(|m| m.to_agent_mode()).collect();
    Ok(ProviderCatalogData {
        models,
        modes: if modes.is_empty() { defaults() } else { modes },
        default_mode_id: None,
        error: None,
    })
}

/// The commands for an agent that does not run yet.
pub async fn list_opencode_commands(
    provider: &ResolvedProviderConfig,
    cwd: &std::path::Path,
) -> Result<Vec<AgentSlashCommand>, String> {
    let server = Server::for_provider(provider, cwd).await?;
    let listed = if server.is_v2() {
        v2::commands(&server, cwd).await
    } else {
        commands::list(&server.target, &cwd.to_string_lossy()).await
    };
    server.close().await;
    Ok(listed.unwrap_or_else(|error| {
        eprintln!("{error}");
        commands::builtin()
    }))
}

async fn v1_catalog(
    provider_id: &str,
    target: &HttpTarget,
    cwd: &std::path::Path,
) -> Result<(Vec<AgentModelDefinition>, Vec<AgentMode>), String> {
    let query = format!("?directory={}", url_encode(&cwd.to_string_lossy()));
    let get = async |path| {
        let path = format!("{path}{query}");
        target.request_json("GET", &path, None, HTTP_TIMEOUT).await
    };
    let models = parse_v1_models(provider_id, &get("/provider").await?);
    let agents = get("/agent").await.unwrap_or_default();
    Ok((models, parse_agents_as_modes(&agents)))
}

fn parse_v2_models(provider_id: &str, value: &Value) -> Vec<AgentModelDefinition> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|m| m.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .filter_map(|m| {
            let pid = m.get("providerID").and_then(Value::as_str)?;
            let mid = m.get("id").and_then(Value::as_str)?;
            let label = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(mid)
                .to_owned();
            let variants = m
                .get("variants")
                .and_then(Value::as_array)
                .filter(|v| !v.is_empty())
                .map(|arr| {
                    let mut opts = vec![AgentSelectOption {
                        id: "default".to_owned(),
                        label: "Default".to_owned(),
                        description: None,
                        is_default: Some(true),
                        metadata: None,
                    }];
                    for v in arr {
                        if let Some(id) = v.get("id").and_then(Value::as_str)
                            && id != "default"
                        {
                            opts.push(AgentSelectOption {
                                id: id.to_owned(),
                                label: id.to_owned(),
                                description: None,
                                is_default: None,
                                metadata: None,
                            });
                        }
                    }
                    opts
                });
            let default_thinking_option_id = variants.as_ref().map(|_| "default".to_owned());
            Some(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id: format!("{pid}/{mid}"),
                aliases: None,
                is_selectable: None,
                label,
                description: None,
                is_default: None,
                metadata: None,
                context_window_max_tokens: m.pointer("/limit/context").and_then(Value::as_u64),
                thinking_options: variants,
                default_thinking_option_id,
                legacy: None,
            })
        })
        .collect()
}

fn parse_v1_models(provider_id: &str, value: &Value) -> Vec<AgentModelDefinition> {
    let connected: Vec<&str> = value
        .get("connected")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(all) = value.get("all").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for prov in all {
        let Some(pid) = prov.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !connected.is_empty() && !connected.contains(&pid) {
            continue;
        }
        let Some(models_obj) = prov.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (mid, m) in models_obj {
            let label = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(mid)
                .to_owned();
            out.push(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id: format!("{pid}/{mid}"),
                aliases: None,
                is_selectable: None,
                label,
                description: None,
                is_default: None,
                metadata: None,
                context_window_max_tokens: m.pointer("/limit/context").and_then(Value::as_u64),
                thinking_options: None,
                default_thinking_option_id: None,
                legacy: None,
            });
        }
    }
    out
}

fn parse_agents_as_modes(value: &Value) -> Vec<AgentMode> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|a| {
            !a.get("hidden").and_then(Value::as_bool).unwrap_or(false)
                && a.get("mode").and_then(Value::as_str) != Some("subagent")
        })
        .filter_map(|a| {
            let id = a
                .get("id")
                .or_else(|| a.get("name"))
                .and_then(Value::as_str)?;
            let label = a.get("name").and_then(Value::as_str).unwrap_or(id);
            Some(AgentMode {
                id: id.to_owned(),
                label: label.to_owned(),
                description: a
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                icon: None,
                color_tier: None,
                is_unattended: None,
            })
        })
        .collect()
}

/// The timeline event of a message part, if it shows as one.
fn part_event(provider: &str, part: &Value) -> Option<AgentStreamEvent> {
    let text = || {
        part["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let item = match part["type"].as_str()? {
        "text" => assistant_chunk(text()?, part["messageID"].as_str().map(str::to_owned)),
        "reasoning" => reasoning_item(text()?),
        "tool" if is_todo_write(part) => {
            let state = &part["state"];
            let todos = ["input", "output", "metadata"]
                .into_iter()
                .find_map(|key| todo_list(&state[key]))?;
            AgentTimelineItem::Todo { items: todos }
        }
        "tool" => {
            let name = part["tool"].as_str().unwrap_or("tool").to_owned();
            let call_id = part["callID"]
                .as_str()
                .or_else(|| part["id"].as_str())
                .unwrap_or("part")
                .to_owned();
            let state = &part["state"];
            let status = match state["status"].as_str() {
                Some("completed") => ToolCallStatus::Completed,
                Some("error") => ToolCallStatus::Failed,
                _ => ToolCallStatus::Running,
            };
            let input = state.get("input").cloned().unwrap_or_else(|| json!({}));
            let output = state["output"].as_str();
            let mut detail = v2::tool_detail(&name, &input, output, &state["metadata"]);
            if let ToolCallDetail::SubAgent {
                child_session_id: child @ None,
                ..
            } = &mut detail
            {
                *child = output.and_then(named_session);
            }
            let error = state["error"].as_str().map(str::to_owned);
            tool_call_item(call_id, name, status, detail, error)
        }
        _ => return None,
    };
    Some(timeline_event(provider, item))
}

/// The answer to a prompt with a JSON schema, which has no text part of its own.
fn structured_answer(info: &Value) -> Option<String> {
    match &info["structured"] {
        Value::Null => None,
        Value::String(text) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
        value => Some(value.to_string()),
    }
}

/// The session that a `task` result names as `task_id: ses_1`.
fn named_session(output: &str) -> Option<String> {
    let (_, rest) = output.split_once("task_id:")?;
    let rest = rest.trim_start();
    let id = rest.strip_prefix("ses_")?;
    let end = id
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(id.len());
    (end > 0).then(|| format!("ses_{}", &id[..end]))
}

fn is_todo_write(part: &Value) -> bool {
    part["type"] == "tool"
        && part["tool"]
            .as_str()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("todowrite"))
}

/// A todo list, the record holding it, or either one as JSON text.
fn todo_list(value: &Value) -> Option<Vec<TodoItem>> {
    match value {
        Value::String(text) => todo_list(&serde_json::from_str(text).ok()?),
        Value::Object(record) => todo_list(record.get("todos")?),
        Value::Array(todos) => Some(
            todos
                .iter()
                .filter_map(|todo| {
                    let text = todo["content"].as_str()?.trim();
                    let status = todo["status"].as_str().unwrap_or_default();
                    (!text.is_empty()).then(|| todo_item(text.to_owned(), status.trim(), None))
                })
                .collect(),
        ),
        _ => None,
    }
}

impl Parts {
    /// For a session whose rows show these parts already.
    fn shown(parts: impl Iterator<Item = String>) -> Self {
        Self {
            closed: parts.collect(),
            ..Self::default()
        }
    }

    /// What an event about messages adds to the timeline.
    fn items(
        &mut self,
        provider: &str,
        kind: &str,
        props: &Value,
        images: Option<&ProviderImageStore>,
    ) -> Vec<AgentTimelineItem> {
        match kind {
            "message.part.updated" => self.updated(provider, &props["part"], images),
            "message.part.delta" => self.delta(props).into_iter().collect(),
            "message.updated" => {
                let info = &props["info"];
                let id = info["id"].as_str().unwrap_or_default().to_owned();
                if info["role"] == "user" {
                    self.user_messages.insert(id);
                } else if import::is_summary(info) {
                    self.summaries.insert(id);
                } else if !info["time"]["completed"].is_null()
                    && let Some(text) = structured_answer(info)
                    && self.closed.insert(format!("structured-{id}"))
                {
                    return vec![assistant_chunk(text, Some(id))];
                }
                Vec::new()
            }
            "session.compacted" => vec![compaction_item(false, None)],
            "todo.updated" => {
                let todos = todo_list(&props["todos"]);
                let list = todos.map(|items| AgentTimelineItem::Todo { items });
                list.into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    fn updated(
        &mut self,
        provider: &str,
        part: &Value,
        images: Option<&ProviderImageStore>,
    ) -> Vec<AgentTimelineItem> {
        let message_id = part["messageID"].as_str().unwrap_or_default();
        if self.compacting && part["type"] == "text" && !self.user_messages.contains(message_id) {
            self.summaries.insert(message_id.to_owned());
        }
        // `todo.updated` reports the list.
        if is_todo_write(part) || self.summaries.contains(message_id) {
            return Vec::new();
        }
        if part["type"] == "compaction" {
            let id = part["id"].as_str().unwrap_or_default().to_owned();
            let mut item = compaction_item(true, None);
            if let AgentTimelineItem::Compaction { trigger, .. } = &mut item {
                *trigger = Some(if part["auto"] == true {
                    CompactionTrigger::Auto
                } else {
                    CompactionTrigger::Manual
                });
            }
            return self.closed.insert(id).then_some(item).into_iter().collect();
        }
        let mut part = part.clone();
        if matches!(part["type"].as_str(), Some("text" | "reasoning")) {
            let part_id = part["id"].as_str().unwrap_or("part").to_owned();
            let message_id = part["messageID"].as_str().unwrap_or_default();
            if part["type"] == "reasoning" {
                self.reasoning.insert(part_id.clone());
            }
            if self.user_messages.contains(message_id) {
                let text = part["text"].as_str().unwrap_or_default();
                // OpenCode marks the text that it adds itself.
                let sent = !text.is_empty()
                    && part["synthetic"] != true
                    && !self.own_prompts.contains(message_id)
                    && !self.closed.contains(&part_id)
                    && self.closed.insert(message_id.to_owned());
                let row = sent.then(|| user_message(text.to_owned(), Some(message_id.to_owned())));
                return row.into_iter().collect();
            }
            // The deltas already showed the text, except for what they left out.
            if part["time"]["end"].is_null() || !self.closed.insert(part_id.clone()) {
                return Vec::new();
            }
            let text = part["text"].as_str().unwrap_or_default();
            let rest = self.texts.advance(&part_id, text).unwrap_or_default();
            self.texts.remove(&part_id);
            part["text"] = Value::String(rest);
        }
        let mut items: Vec<_> = part_event(provider, &part)
            .and_then(super::import::timeline_item)
            .into_iter()
            .collect();
        // OpenCode can report a finished call again, but its images show once.
        if part["type"] == "tool"
            && part["state"]["status"] == "completed"
            && let Some(id) = part["id"].as_str()
            && self.closed.insert(id.to_owned())
        {
            items.extend(import::attached_images(&part, images));
        }
        items
    }

    fn delta(&mut self, props: &Value) -> Option<AgentTimelineItem> {
        let part_id = props["partID"].as_str().unwrap_or("part");
        let delta = props["delta"].as_str().unwrap_or_default();
        let field = props["field"].as_str().unwrap_or("text");
        let message_id = props["messageID"].as_str();
        let reasoning = field == "reasoning" || self.reasoning.contains(part_id);
        if self.compacting
            && !reasoning
            && let Some(id) = message_id
            && !self.user_messages.contains(id)
        {
            self.summaries.insert(id.to_owned());
        }
        if delta.is_empty()
            || !(reasoning || field == "text")
            || self.closed.contains(part_id)
            || message_id
                .is_some_and(|id| self.user_messages.contains(id) || self.summaries.contains(id))
        {
            return None;
        }
        self.texts.push(part_id, delta);
        Some(if reasoning {
            reasoning_item(delta.to_owned())
        } else {
            let message_id = message_id.unwrap_or(part_id).to_owned();
            assistant_chunk(delta.to_owned(), Some(message_id))
        })
    }
}

impl Drop for OpenCodeAgentSession {
    fn drop(&mut self) {
        if let Some(task) = self.sse_task.take() {
            task.abort();
        }
    }
}

/// Returns the permission request that is to be allowed without the user.
fn handle_opencode_event(
    provider: &str,
    session_id: &str,
    ev: &Value,
    shared: &Arc<Mutex<OpenCodeSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) -> Option<Value> {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let props = ev.get("properties").unwrap_or(&Value::Null);
    let ev_sid = props
        .get("sessionID")
        .or_else(|| props.pointer("/part/sessionID"))
        .or_else(|| props.pointer("/info/sessionID"))
        .and_then(Value::as_str);
    let own = ev_sid == Some(session_id);
    let turn = {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *st;
        let images = st.images.as_ref();
        let mut events = Vec::new();
        let runs = own
            && kind == "session.status"
            && matches!(props["status"]["type"].as_str(), Some("busy" | "retry"));
        if runs {
            st.run_ends = false;
        }
        // OpenCode goes on by itself, for one when a background task is done.
        if runs
            && st.active_turn_id.is_none()
            && matches!(st.process_state, ClaudeProcessState::Ready { .. })
        {
            let turn = new_id();
            st.active_turn_id = Some(turn.clone());
            st.prompt_id = None;
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
            events.push(turn_started(provider, Some(turn)));
        }
        let other = ev_sid.filter(|session| *session != session_id);
        if st.auto_accept
            && matches!(kind, "permission.updated" | "permission.asked")
            && other.is_none_or(|session| st.subagents.knows(session))
        {
            return Some(props.clone());
        }
        events.extend(st.requests.answered(provider, kind, props));
        if matches!(kind, "session.created" | "session.updated") {
            let info = &props["info"];
            st.subagents
                .session(provider, session_id, info, &mut events);
        } else if let Some(other) = other {
            st.subagents
                .event(provider, other, kind, props, images, &mut events);
            if st.subagents.knows(other) {
                events.extend(st.requests.ask(provider, other, kind, props));
            }
        } else {
            events.extend(st.requests.ask(provider, session_id, kind, props));
            for mut item in st.parts.items(provider, kind, props, images) {
                st.subagents.call(provider, &mut item, &mut events);
                events.push(timeline_event(provider, item));
            }
        }
        for event in events {
            let _ = tx.send(event);
        }
        if !(own && matches!(kind, "session.idle" | "session.error")) {
            return None;
        }
        // The next turn can have started already.
        if std::mem::replace(&mut st.run_ends, kind == "session.error") && kind == "session.idle" {
            return None;
        }
        st.parts.compacting = false;
        st.process_state = ClaudeProcessState::Ready {
            session_id: st.session_id.clone(),
        };
        Some(st.active_turn_id.take()?)
    };
    let error = &props["error"];
    let _ = tx.send(if kind == "session.idle" {
        turn_completed(provider, turn)
    } else if error["name"] == "MessageAbortedError" {
        turn_canceled(provider, turn, "interrupted")
    } else {
        let message = error["message"]
            .as_str()
            .or_else(|| error["data"]["message"].as_str());
        let message = message.unwrap_or("OpenCode session error").to_owned();
        turn_failed(provider, turn, message, None)
    });
    None
}

/// An id of a message, which OpenCode sorts by the time in it (upstream
/// `createOpenCodeMessageId`).
fn new_message_id() -> String {
    const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    static LAST: Mutex<u64> = Mutex::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |now| now.as_millis() as u64) * 0x1000;
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = (now + 1).max(*last + 1);
    let time = *last & 0xffff_ffff_ffff;
    let random = uuid::Uuid::new_v4().into_bytes();
    let random = random
        .iter()
        .take(14)
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % 62]));
    format!("msg_{time:012x}{}", random.collect::<String>())
}

/// Reads what the subagents of a resumed session did before.
async fn restore_subagents(
    target: &HttpTarget,
    provider: &str,
    session: &str,
    cwd: &str,
    shared: &Mutex<OpenCodeSharedState>,
) -> Result<Vec<ChildHistoryEntry>, String> {
    let path = format!(
        "/session/{}/message?directory={}",
        url_encode(session),
        url_encode(cwd)
    );
    let messages = target
        .request_json("GET", &path, None, HTTP_TIMEOUT)
        .await?;
    let messages: Vec<&Value> = messages.as_array().into_iter().flatten().collect();
    let state = || shared.lock().unwrap_or_else(|e| e.into_inner());
    let images = state().images.clone();
    let children =
        subagents::read(target, provider, session, cwd, &messages, images.as_ref()).await?;
    state().subagents.restore(&children);
    Ok(subagents::entries(provider, children))
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_adds_only_new_text_and_never_the_prompt() {
        let home = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let uid = std::os::unix::fs::MetadataExt::uid(&home.path().metadata().unwrap());
        #[cfg(not(unix))]
        let uid = 0;
        let shared = Arc::new(Mutex::new(OpenCodeSharedState {
            process_state: ClaudeProcessState::Ready { session_id: None },
            session_id: None,
            model: None,
            mode_id: None,
            thinking_option_id: None,
            system_prompt: None,
            active_turn_id: None,
            prompt_id: None,
            run_ends: false,
            auto_accept: false,
            commands: Vec::new(),
            parts: Parts {
                own_prompts: HashSet::from(["m1".to_owned()]),
                ..Parts::default()
            },
            subagents: subagents::Subagents::default(),
            requests: requests::Requests::default(),
            images: Some(ProviderImageStore::new(home.path(), uid, |_| {
                Ok("shot".to_owned())
            })),
        }));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let part = |id: &str, message: &str, kind: &str, text: &str, end: Value| {
            json!({"type": "message.part.updated", "properties": {"part": {
                "id": id, "messageID": message, "sessionID": "s", "type": kind, "text": text,
                "time": {"start": 1, "end": end},
            }}})
        };
        let delta = |id: &str, text: &str| {
            json!({"type": "message.part.delta", "properties": {
                "sessionID": "s", "messageID": "m2", "partID": id, "field": "text", "delta": text,
            }})
        };
        let shot = json!({"type": "message.part.updated", "properties": {"part": {
            "id": "p4", "callID": "c", "messageID": "m2", "sessionID": "s", "type": "tool",
            "tool": "shot", "state": {"status": "completed", "input": {}, "output": "", "attachments": [
                {"mime": "image/png", "url": "data:image/png;base64,iVBORw0KGgo="}]},
        }}});
        let message = |id: &str, role: &str| {
            json!({"type": "message.updated", "properties": {
                "info": {"id": id, "role": role, "sessionID": "s"},
            }})
        };
        for event in [
            message("m1", "user"),
            part("p1", "m1", "text", "Say hello", json!(2)),
            message("m2", "assistant"),
            part("p2", "m2", "reasoning", "", Value::Null),
            delta("p2", "Hm"),
            part("p2", "m2", "reasoning", "Hm", json!(2)),
            part("p3", "m2", "text", "", Value::Null),
            delta("p3", "Hel"),
            delta("p3", "lo"),
            part("p3", "m2", "text", "Hello.", json!(2)),
            part("p3", "m2", "text", "Hello.", json!(2)),
            shot.clone(),
            shot,
        ] {
            handle_opencode_event("opencode", "s", &event, &shared, &tx);
        }
        let mut items = Vec::new();
        while let Ok(AgentStreamEvent::Timeline { item, .. }) = rx.try_recv() {
            items.push(*item);
        }
        let shown = items.split_off(4);
        let images = shown.iter().filter(|item| {
            matches!(item, AgentTimelineItem::AssistantMessage { text, .. } if text.contains("shot.png"))
        });
        assert_eq!((shown.len(), images.count()), (3, 1), "{shown:?}");
        let chunk = |text: &str| assistant_chunk(text.into(), Some("m2".into()));
        assert_eq!(
            items,
            [
                reasoning_item("Hm".into()),
                chunk("Hel"),
                chunk("lo"),
                chunk(".")
            ]
        );
    }

    #[test]
    fn a_stored_answer_to_a_schema_shows_without_a_text_part() {
        let answer = json!({"info": {"id": "m1", "role": "assistant", "structured": {"ok": true}},
            "parts": [{"id": "p1", "messageID": "m1", "type": "step-start"}]});
        let worded = json!({"info": {"id": "m2", "role": "assistant", "structured": " yes "},
            "parts": [{"id": "p2", "messageID": "m2", "type": "text", "text": "Yes."}]});
        let shown: Vec<_> = import::history("opencode", &[&answer, &worded], None)
            .into_iter()
            .map(|row| row.item)
            .collect();
        assert_eq!(
            shown,
            [
                assistant_chunk(r#"{"ok":true}"#.into(), Some("m1".into())),
                assistant_chunk("Yes.".into(), Some("m2".into())),
            ]
        );
    }

    #[test]
    fn only_this_machine_is_local() {
        let local = |url: &str| HttpTarget::from_url(url, None).unwrap().is_local();
        for url in [
            "http://localhost:1",
            "http://127.0.0.1:1",
            "http://0.0.0.0:1",
            "http://[::1]:1",
        ] {
            assert!(local(url), "{url}");
        }
        // Addresses kept for documentation (RFC 5737), and a name.
        assert!(!local("http://192.0.2.1:1"));
        assert!(!local("http://example.org:1"));
    }
}
