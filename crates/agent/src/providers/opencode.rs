//! OpenCode HTTP + SSE backend (supporting both v1 and v2 APIs).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentModelDefinition, AgentPermissionResponse,
    AgentSelectOption, AgentSlashCommand, AgentStreamEvent, AgentTimelineItem,
    PermissionRequestKind, TodoItem, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::ProviderImageStore;
use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;

use super::common::{
    STOP_PROBE_TIMEOUT, base64_encode, default_provider_capabilities, drain_into_buffer,
    extract_prompt_parts, is_paseo_mcp, map_tool_detail, mode_changed, new_id, permission_event,
    permission_is_allow, reasoning_item, timeline_event, todo_item, tool_call_item, turn_completed,
    turn_failed, turn_started,
};
use super::manifest::{OPENCODE_MODES, apply_merged_env};
use super::session::{ProviderCatalogData, ProviderLaunchSpec, StoredPrompt, wrapped_command};
use super::stream::{StreamedText, assistant_chunk};

pub(super) mod import;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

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

            let mut content_length: Option<usize> = None;
            let mut chunked = false;
            loop {
                let mut line = String::new();
                let n = reader
                    .read_line(&mut line)
                    .await
                    .map_err(|e| e.to_string())?;
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim();
                    if key == "content-length" {
                        content_length = val.parse::<usize>().ok();
                    } else if key == "transfer-encoding"
                        && val.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    }
                }
            }

            let body_bytes = if chunked {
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

    async fn connect_sse(&self, path: &str) -> Result<BufReader<TcpStream>, String> {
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
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        Ok(reader)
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

async fn resolve_server(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    cwd: &std::path::Path,
    wrap: &[String],
) -> Result<(HttpTarget, OpenCodeApiVersion, Option<Child>), String> {
    let password = env
        .get("OPENCODE_SERVER_PASSWORD")
        .cloned()
        .or_else(|| std::env::var("OPENCODE_SERVER_PASSWORD").ok());

    if let Some(url) = env
        .get("OPENCODE_SERVER_URL")
        .cloned()
        .or_else(|| std::env::var("OPENCODE_SERVER_URL").ok())
        .filter(|u| !u.trim().is_empty())
    {
        if !wrap.is_empty() {
            return Err(format!(
                "Provider '{provider_id}' cannot run a session behind a launch wrap: OPENCODE_SERVER_URL names a server that is already running"
            ));
        }
        let target = HttpTarget::from_url(url.trim(), password.as_deref())?;
        let api_version = detect_api_version_from_server(&target).await;
        return Ok((target, api_version, None));
    }

    let program = command
        .first()
        .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
    let args = command.get(1..).unwrap_or(&[]);
    let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
    let api_version = match super::manifest::probe_cli_version(&executable, args, env).await {
        Ok(line) if line.contains(" 2.") || line.starts_with("2.") || line.starts_with("v2.") => {
            OpenCodeApiVersion::V2
        }
        _ => OpenCodeApiVersion::V1,
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Failed to allocate OpenCode port: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);

    let (executable, args) = wrapped_command(wrap, executable, args);
    let mut cmd = Command::new(&executable);
    crate::process::configure_background_command(&mut cmd);
    cmd.args(args)
        .args([
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_merged_env(&mut cmd, env);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn OpenCode serve: {e}"))?;
    let url = format!("http://127.0.0.1:{port}");
    let target = HttpTarget::from_url(&url, password.as_deref())?;

    // Wait until the server accepts TCP connections.
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("OpenCode serve exited early with {status}"));
        }
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err("Timed out waiting for OpenCode serve to listen".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Ok((target, api_version, Some(child)))
}

async fn detect_api_version_from_server(target: &HttpTarget) -> OpenCodeApiVersion {
    if let Ok(info) = target
        .request_json("GET", "/server/info", None, Duration::from_secs(5))
        .await
        && info
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(|v| v.starts_with("2.") || v.starts_with("v2."))
    {
        return OpenCodeApiVersion::V2;
    }
    OpenCodeApiVersion::V1
}

/// Upstream `configureMcpServers`. OpenCode offers a server to every session of the directory, so
/// only an OpenCode server of the agent's own takes them.
async fn register_mcp_servers(
    target: &HttpTarget,
    api_version: OpenCodeApiVersion,
    own_server: bool,
    spec: &ProviderLaunchSpec,
) -> Result<(), String> {
    let path = format!("/mcp?directory={}", url_encode(&spec.cwd.to_string_lossy()));
    for (name, config) in &spec.mcp_servers {
        let paseo = is_paseo_mcp(config);
        if api_version == OpenCodeApiVersion::V2 || !own_server {
            if paseo {
                continue;
            }
            return Err(if own_server {
                "MCP servers are not supported for OpenCode 2 yet".to_owned()
            } else {
                "MCP servers cannot be added to the shared server in OPENCODE_SERVER_URL".to_owned()
            });
        }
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
    /// The text sent for each unfinished part.
    texts: StreamedText,
    /// Finished text parts, which OpenCode can report again.
    closed_parts: HashSet<String>,
    reasoning_parts: HashSet<String>,
    user_messages: HashSet<String>,
    images: Option<ProviderImageStore>,
}

/// Live OpenCode HTTP + SSE agent session.
pub struct OpenCodeAgentSession {
    provider_id: String,
    cwd: String,
    target: HttpTarget,
    api_version: OpenCodeApiVersion,
    child: Mutex<Option<Child>>,
    shared: Arc<Mutex<OpenCodeSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    events_tx: mpsc::UnboundedSender<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    sse_task: Option<tokio::task::JoinHandle<()>>,
    capabilities: AgentCapabilityFlags,
}

impl OpenCodeAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        let mut command = vec![spec.executable.to_string_lossy().into_owned()];
        command.extend(spec.args.clone());
        let (target, api_version, child) = resolve_server(
            &spec.provider_id,
            &command,
            &spec.env,
            &spec.cwd,
            &spec.launch_wrap,
        )
        .await?;
        register_mcp_servers(&target, api_version, child.is_some(), &spec).await?;

        let session_id = if let Some(resume_id) = spec.resume_session_id.as_deref() {
            target
                .request_json("GET", &format!("/session/{resume_id}"), None, HTTP_TIMEOUT)
                .await
                .map_err(|e| format!("OpenCode resume failed: {e}"))?;
            resume_id.to_owned()
        } else {
            let body = match api_version {
                OpenCodeApiVersion::V2 => json!({
                    "location": { "directory": spec.cwd.to_string_lossy() },
                    "agent": spec.mode_id.clone().unwrap_or_else(|| "build".to_owned()),
                }),
                OpenCodeApiVersion::V1 => json!({}),
            };
            let path = format!(
                "/session?directory={}",
                url_encode(&spec.cwd.to_string_lossy())
            );
            let created = target
                .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
                .await
                .map_err(|e| format!("OpenCode session create failed: {e}"))?;
            created
                .get("id")
                .or_else(|| created.pointer("/data/id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "OpenCode session create response missing id".to_owned())?
        };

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
            texts: StreamedText::default(),
            closed_parts: HashSet::new(),
            reasoning_parts: HashSet::new(),
            user_messages: HashSet::new(),
            images: None,
        }));

        let target_sse = target.clone();
        let shared_sse = shared.clone();
        let tx_sse = events_tx.clone();
        let provider_sse = spec.provider_id.clone();
        let sid_sse = session_id;
        let cwd_enc = url_encode(&spec.cwd.to_string_lossy());
        let sse_task = tokio::spawn(async move {
            let sse_path = format!("/event?directory={cwd_enc}");
            let Ok(mut reader) = target_sse.connect_sse(&sse_path).await else {
                return;
            };
            let mut data_buf = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if let Some(rest) = trimmed.strip_prefix("data:") {
                            data_buf.push_str(rest.trim_start());
                            data_buf.push('\n');
                        } else if trimmed.is_empty() && !data_buf.is_empty() {
                            let payload = std::mem::take(&mut data_buf);
                            if let Ok(json_val) = serde_json::from_str::<Value>(payload.trim()) {
                                handle_opencode_event(
                                    &provider_sse,
                                    &sid_sse,
                                    &json_val,
                                    &shared_sse,
                                    &tx_sse,
                                );
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            provider_id: spec.provider_id,
            cwd: spec.cwd.to_string_lossy().into_owned(),
            target,
            api_version,
            child: Mutex::new(child),
            shared,
            events_rx,
            events_tx,
            event_buf: VecDeque::new(),
            sse_task: Some(sse_task),
            capabilities: AgentCapabilityFlags {
                supports_rewind_both: api_version == OpenCodeApiVersion::V1,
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
        let (text, images) = extract_prompt_parts(&input);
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

        let turn_id = new_id();
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        let _ = self
            .events_tx
            .send(turn_started(&self.provider_id, Some(turn_id.clone())));

        let path = match self.api_version {
            OpenCodeApiVersion::V2 => format!("/session/{session_id}/prompt"),
            OpenCodeApiVersion::V1 => format!("/session/{session_id}/prompt_async"),
        };
        if let Err(err) = self
            .target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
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

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.images = Some(store);
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let Some(session_id) = self.session_id() else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let path = match self.api_version {
            OpenCodeApiVersion::V2 => format!("/session/{session_id}/interrupt"),
            OpenCodeApiVersion::V1 => format!("/session/{session_id}/abort"),
        };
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
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active OpenCode session",
            actual: "missing session_id".to_owned(),
        })?;
        let reply = if permission_is_allow(&response) {
            "once"
        } else {
            "reject"
        };
        let (path, body) = match self.api_version {
            OpenCodeApiVersion::V2 => (
                format!("/permission/{request_id}/reply"),
                json!({ "reply": reply }),
            ),
            OpenCodeApiVersion::V1 => (
                format!("/session/{session_id}/permissions/{request_id}"),
                json!({ "response": reply }),
            ),
        };
        self.target
            .request_json("POST", &path, Some(&body), HTTP_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e,
            })
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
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

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        Vec::new()
    }

    pub fn can_stop_runtime(&self) -> bool {
        !matches!(self.process_state(), ClaudeProcessState::InTurn { .. })
    }

    /// Whether neither the session nor a subagent of it still works or keeps a terminal open.
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        // OpenCode 2 reports its work through other endpoints.
        if !self.can_stop_runtime() || self.api_version == OpenCodeApiVersion::V2 {
            return false;
        }
        self.family_is_idle().await.unwrap_or(false)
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
            let parts = message["parts"].as_array().into_iter().flatten();
            // A prompt can be an image alone. OpenCode also adds messages of its own.
            let written = !text.is_empty() || parts.into_iter().any(|part| part["type"] == "file");
            (info["role"] == "user" && written).then_some(())?;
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
        if let Some(mut child) = child {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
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
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ProviderCatalogData, String> {
    let cwd = std::env::temp_dir();
    let (target, api_version, mut child) =
        resolve_server(provider_id, command, env, &cwd, &[]).await?;
    let result = async {
        match api_version {
            OpenCodeApiVersion::V2 => {
                let models_res = target
                    .request_json("GET", "/model", None, HTTP_TIMEOUT)
                    .await?;
                let agents_res = target
                    .request_json("GET", "/agent", None, HTTP_TIMEOUT)
                    .await
                    .unwrap_or(Value::Null);
                let models = parse_v2_models(provider_id, &models_res);
                let modes = parse_agents_as_modes(&agents_res);
                Ok::<ProviderCatalogData, String>(ProviderCatalogData {
                    models,
                    modes: if modes.is_empty() {
                        OPENCODE_MODES.iter().map(|m| m.to_agent_mode()).collect()
                    } else {
                        modes
                    },
                    default_mode_id: None,
                    error: None,
                })
            }
            OpenCodeApiVersion::V1 => {
                let providers_res = target
                    .request_json("GET", "/provider", None, HTTP_TIMEOUT)
                    .await?;
                let agents_res = target
                    .request_json("GET", "/agent", None, HTTP_TIMEOUT)
                    .await
                    .unwrap_or(Value::Null);
                let models = parse_v1_models(provider_id, &providers_res);
                let modes = parse_agents_as_modes(&agents_res);
                Ok::<ProviderCatalogData, String>(ProviderCatalogData {
                    models,
                    modes: if modes.is_empty() {
                        OPENCODE_MODES.iter().map(|m| m.to_agent_mode()).collect()
                    } else {
                        modes
                    },
                    default_mode_id: None,
                    error: None,
                })
            }
        }
    }
    .await;

    if let Some(mut c) = child.take() {
        let _ = c.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
    }

    result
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
            let detail = map_tool_detail(&name, &input, state["output"].as_str());
            let error = state["error"].as_str().map(str::to_owned);
            tool_call_item(call_id, name, status, detail, error)
        }
        _ => return None,
    };
    Some(timeline_event(provider, item))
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

fn handle_opencode_event(
    provider: &str,
    session_id: &str,
    ev: &Value,
    shared: &Arc<Mutex<OpenCodeSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let props = ev.get("properties").unwrap_or(&Value::Null);
    let ev_sid = props
        .get("sessionID")
        .or_else(|| props.pointer("/part/sessionID"))
        .or_else(|| props.pointer("/info/sessionID"))
        .and_then(Value::as_str);
    if let Some(ev_sid) = ev_sid
        && ev_sid != session_id
    {
        return;
    }

    match kind {
        "message.part.updated" => {
            let part = props.get("part").unwrap_or(&Value::Null);
            // `todo.updated` reports the list.
            if is_todo_write(part) {
                return;
            }
            let mut part = part.clone();
            if matches!(part["type"].as_str(), Some("text" | "reasoning")) {
                let part_id = part["id"].as_str().unwrap_or("part").to_owned();
                let message_id = part["messageID"].as_str().unwrap_or_default();
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                if part["type"] == "reasoning" {
                    st.reasoning_parts.insert(part_id.clone());
                }
                // The deltas already showed the text, except for what they left out.
                if st.user_messages.contains(message_id)
                    || part["time"]["end"].is_null()
                    || !st.closed_parts.insert(part_id.clone())
                {
                    return;
                }
                let text = part["text"].as_str().unwrap_or_default();
                let rest = st.texts.advance(&part_id, text).unwrap_or_default();
                st.texts.remove(&part_id);
                part["text"] = Value::String(rest);
            }
            if let Some(event) = part_event(provider, &part) {
                let _ = tx.send(event);
            }
            // OpenCode can report a finished call again, but its images show once.
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if part["type"] == "tool"
                && part["state"]["status"] == "completed"
                && let Some(id) = part["id"].as_str()
                && st.closed_parts.insert(id.to_owned())
            {
                for item in import::attached_images(&part, st.images.as_ref()) {
                    let _ = tx.send(timeline_event(provider, item));
                }
            }
        }
        "message.updated" => {
            let info = &props["info"];
            if info["role"] == "user"
                && let Some(id) = info["id"].as_str()
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.user_messages.insert(id.to_owned());
            }
        }
        "todo.updated" => {
            if let Some(items) = todo_list(&props["todos"]) {
                let _ = tx.send(timeline_event(provider, AgentTimelineItem::Todo { items }));
            }
        }
        "message.part.delta" => {
            let part_id = props
                .get("partID")
                .and_then(Value::as_str)
                .unwrap_or("part");
            let delta = props.get("delta").and_then(Value::as_str).unwrap_or("");
            let field = props["field"].as_str().unwrap_or("text");
            let message_id = props["messageID"].as_str();
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            let reasoning = field == "reasoning" || st.reasoning_parts.contains(part_id);
            if delta.is_empty()
                || !(reasoning || field == "text")
                || st.closed_parts.contains(part_id)
                || message_id.is_some_and(|id| st.user_messages.contains(id))
            {
                return;
            }
            st.texts.push(part_id, delta);
            let item = if reasoning {
                reasoning_item(delta.to_owned())
            } else {
                let message_id = message_id.unwrap_or(part_id).to_owned();
                assistant_chunk(delta.to_owned(), Some(message_id))
            };
            let _ = tx.send(timeline_event(provider, item));
        }
        "session.idle" => {
            let turn_id = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let tid = st.active_turn_id.take();
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.session_id.clone(),
                };
                tid
            };
            let _ = tx.send(turn_completed(provider, turn_id));
        }
        "session.error" => {
            let turn_id = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let tid = st.active_turn_id.take();
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.session_id.clone(),
                };
                tid
            };
            let error = props
                .pointer("/error/message")
                .or_else(|| props.pointer("/error/data/message"))
                .and_then(Value::as_str)
                .unwrap_or("OpenCode session error")
                .to_owned();
            let _ = tx.send(turn_failed(provider, turn_id, error, None));
        }
        "permission.updated" | "permission.asked" => {
            let req_id = props
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(new_id);
            let name = props
                .get("permission")
                .or_else(|| props.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("permission")
                .to_owned();
            let description = props
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let _ = tx.send(permission_event(
                provider,
                req_id,
                name,
                PermissionRequestKind::Tool,
                description,
                props.clone(),
            ));
        }
        _ => {}
    }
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
            texts: StreamedText::default(),
            closed_parts: HashSet::new(),
            reasoning_parts: HashSet::new(),
            user_messages: HashSet::new(),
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
}
