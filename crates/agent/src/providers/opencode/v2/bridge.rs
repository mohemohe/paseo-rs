//! Gives an OpenCode server that Paseo shares with others the tools of one agent. Paseo connects
//! to the MCP servers itself, and the plugin in OpenCode asks for them over HTTP (upstream
//! `opencode/bridge.ts` and `session-mcp.ts`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use super::super::super::common::{is_paseo_mcp, new_id};
use super::super::super::mcp_client::{McpConnection, McpServer};
use super::super::super::session::ProviderLaunchSpec;
use super::{Api, HTTP_TIMEOUT, READY_TIMEOUT, session_path, timeline};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const UNBIND_TIMEOUT: Duration = Duration::from_secs(2);

struct Hosted {
    connection: Arc<McpConnection>,
    /// The name of the tool on its server.
    name: String,
}

/// The tools of the agent. Paseo's own keep their plain names, which the plugin prefixes.
#[derive(Default)]
struct Tools {
    paseo: HashMap<String, Hosted>,
    paseo_definitions: Vec<Value>,
    mcp: HashMap<String, Hosted>,
    mcp_definitions: Vec<Value>,
    instructions: Vec<String>,
    connections: Vec<Arc<McpConnection>>,
}

impl Tools {
    async fn connect(
        spec: &ProviderLaunchSpec,
        takes: impl Fn(&Value) -> bool,
    ) -> Result<Self, String> {
        let servers = spec.mcp_servers.iter();
        let connecting: Vec<_> = servers
            .filter(|(_, config)| takes(config))
            .map(|(name, config)| {
                let server = McpServer {
                    name: name.clone(),
                    config: config.clone(),
                    cwd: spec.cwd.clone(),
                    env: spec.env.clone(),
                    wrap: spec.launch_wrap.clone(),
                    client_name: "paseo-opencode",
                };
                let task = tokio::spawn(McpConnection::connect(server));
                (name, is_paseo_mcp(config), task)
            })
            .collect();
        let mut tools = Self::default();
        let mut failed = None;
        for (server, paseo, task) in connecting {
            let connected = task.await.map_err(|error| error.to_string());
            match connected.and_then(|connected| connected) {
                Ok(connection) => {
                    let added = tools.add(server, paseo, Arc::new(connection));
                    failed = failed.or(added.err());
                }
                // An agent still works without Paseo's own tools.
                Err(error) if paseo => eprintln!("OpenCode has no Paseo tools: {error}"),
                Err(error) => {
                    failed.get_or_insert(format!(
                        "OpenCode MCP server {server} failed to connect: {error}"
                    ));
                }
            }
        }
        match failed {
            None => Ok(tools),
            Some(error) => {
                tools.close().await;
                Err(error)
            }
        }
    }

    fn add(
        &mut self,
        server: &str,
        paseo: bool,
        connection: Arc<McpConnection>,
    ) -> Result<(), String> {
        self.connections.push(connection.clone());
        for tool in &connection.tools {
            let name = if paseo {
                tool.name.clone()
            } else {
                timeline::tool_name(server, &tool.name)
            };
            let mut definition = json!({
                "name": name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            });
            let hosted = Hosted {
                connection: connection.clone(),
                name: tool.name.clone(),
            };
            if paseo {
                if let Some(title) = &tool.title {
                    definition["title"] = json!(title);
                }
                self.paseo_definitions.push(definition);
                self.paseo.insert(name, hosted);
            } else if self.mcp.insert(name.clone(), hosted).is_some() {
                return Err(format!(
                    "OpenCode MCP tool name {name} is provided by more than one server"
                ));
            } else {
                self.mcp_definitions.push(definition);
            }
        }
        let instructions = connection.instructions.as_deref().map(str::trim);
        if !paseo && let Some(text) = instructions.filter(|text| !text.is_empty()) {
            let lines = text.lines().map(|line| format!("    {line}\n"));
            let lines: String = lines.collect();
            self.instructions
                .push(format!("  <server name=\"{server}\">\n{lines}  </server>"));
        }
        Ok(())
    }

    /// Server instructions in the shape OpenCode gives its own MCP servers.
    fn instructions(&self) -> Option<String> {
        (!self.instructions.is_empty()).then(|| {
            let servers = self.instructions.join("\n");
            format!("<mcp_instructions>\n{servers}\n</mcp_instructions>")
        })
    }

    async fn close(&self) {
        for connection in &self.connections {
            connection.close().await;
        }
    }
}

struct Host {
    tools: Tools,
    token: String,
    api: Api,
    /// What the shells of the session and its subagents see. OpenCode does not hand it down.
    environment: Option<Value>,
}

pub(super) struct Bridge {
    host: Arc<Host>,
    url: String,
    listener: tokio::task::JoinHandle<()>,
}

impl Bridge {
    /// Connects to the MCP servers that `takes` chooses. OpenCode knows nothing of them until
    /// [`Self::bind`].
    pub(super) async fn start(
        api: &Api,
        spec: &ProviderLaunchSpec,
        takes: impl Fn(&Value) -> bool,
        environment: Option<Value>,
    ) -> Result<Self, String> {
        wait_for_plugin(api).await?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await;
        let listener = listener.map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        let host = Arc::new(Host {
            tools: Tools::connect(spec, takes).await?,
            token: format!("{}{}", new_id(), new_id()),
            api: api.clone(),
            environment,
        });
        let listener = tokio::spawn({
            let host = host.clone();
            async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            tokio::spawn(host.clone().serve(stream));
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            }
        });
        Ok(Self {
            host,
            url: format!("http://{address}"),
            listener,
        })
    }

    /// Tells the plugin which session has the tools. It forgets that when the directory unloads,
    /// so this comes before each turn.
    pub(super) async fn bind(&self, session: &str) -> Result<(), String> {
        let answer = self.call("bind", session, HTTP_TIMEOUT).await;
        let answer = answer.map_err(|error| {
            format!("Cannot connect the Paseo tool bridge to OpenCode: {error}")
        })?;
        let output = &answer["output"];
        if let Some(error) = output["error"].as_str() {
            return Err(error.to_owned());
        }
        if !self.host.tools.mcp.is_empty() && output["features"]["mcpTools"] != true {
            return Err("This OpenCode server cannot run the agent's MCP servers. \
                 Update OpenCode to 2.0.29 or newer."
                .to_owned());
        }
        Ok(())
    }

    /// Gives the session what its shells see.
    pub(super) async fn prepare(&self, session: &str) -> Result<(), String> {
        self.host.prepare(session).await
    }

    async fn call(&self, method: &str, session: &str, wait: Duration) -> Result<Value, String> {
        let api = &self.host.api;
        let path = format!("/rpc/paseo.bridge/{method}?{}", api.location);
        let body = json!({"input": {
            "sessionID": session,
            "baseUrl": self.url,
            "token": self.host.token,
        }});
        Ok(api.call("POST", &path, Some(&body), wait).await?)
    }

    pub(super) async fn close(&self, session: &str) {
        let _ = self.call("unbind", session, UNBIND_TIMEOUT).await;
        self.listener.abort();
        self.host.tools.close().await;
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

/// Whether a server that the user named has the plugin and can reach this machine.
pub(super) async fn is_available(api: &Api) -> bool {
    let plugins = api.listed("/plugin").await.unwrap_or_default();
    let mut plugins = plugins.iter();
    api.target.is_local()
        && plugins.any(|plugin| plugin["id"] == "paseo" && plugin["state"]["status"] == "active")
}

async fn wait_for_plugin(api: &Api) -> Result<(), String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let plugins = api.listed("/plugin").await?;
        let own = plugins.iter().find(|plugin| plugin["id"] == "paseo");
        let state = own.map_or(&Value::Null, |plugin| &plugin["state"]);
        if state["status"] == "active" {
            return Ok(());
        }
        if state["status"] == "failed" {
            let error = state["error"].as_str().unwrap_or("unknown error");
            return Err(format!("OpenCode did not start the Paseo plugin: {error}"));
        }
        if Instant::now() >= deadline {
            return Err("OpenCode did not load the Paseo plugin in time".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The status and the body of an answer.
type Answer = (u16, Value);

fn refusal(status: u16, error: impl Into<String>) -> Answer {
    (status, json!({"error": error.into()}))
}

impl Host {
    async fn prepare(&self, session: &str) -> Result<(), String> {
        if let Some(environment) = &self.environment {
            let path = session_path(session, "/environment");
            let body = json!({"variables": environment});
            let sent = self.api.call("PUT", &path, Some(&body), HTTP_TIMEOUT);
            sent.await?;
        }
        Ok(())
    }

    async fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let (status, body) = match read_request(&mut stream).await {
            Ok(request) => self.answer(&request, &mut stream).await,
            Err(answer) => answer,
        };
        let body = body.to_string();
        let head = format!(
            "HTTP/1.1 {status} Paseo\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all((head + &body).as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn answer(&self, request: &Request, stream: &mut BufReader<TcpStream>) -> Answer {
        if request.token.as_deref() != Some(self.token.as_str()) {
            return refusal(401, "Unauthorized");
        }
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        let path = path.strip_prefix("/_internal/opencode/").unwrap_or("");
        let parts: Vec<String> = path.split('/').map(url_decode).collect();
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        let tools = &self.tools;
        // Every route but the first names the session, which the token names already.
        let (hosted, name) = match (request.method.as_str(), parts.as_slice()) {
            ("GET", ["tools"]) => {
                let offered = json!({
                    "tools": tools.paseo_definitions,
                    "mcpTools": tools.mcp_definitions,
                });
                return (200, offered);
            }
            ("GET", ["sessions", _, "context"]) if query.contains("tools") => {
                let mut context = json!({
                    "env": {},
                    "tools": tools.paseo_definitions.iter().map(|tool| &tool["name"]).collect::<Vec<_>>(),
                    "mcpTools": tools.mcp_definitions,
                });
                if let Some(instructions) = tools.instructions() {
                    context["mcpInstructions"] = json!(instructions);
                }
                return (200, context);
            }
            ("GET", ["sessions", _, "context"]) => return (200, json!({"env": {}})),
            ("POST", ["sessions", _, "descendants", child]) => {
                return match self.prepare(child).await {
                    Ok(()) => (200, json!({})),
                    Err(error) => refusal(500, error),
                };
            }
            ("POST", ["sessions", _, "tools", name]) => (tools.paseo.get(*name), *name),
            ("POST", ["sessions", _, "mcp-tools", name]) => (tools.mcp.get(*name), *name),
            _ => return refusal(404, "Not found"),
        };
        let Some(hosted) = hosted else {
            return refusal(404, format!("Tool not found: {name}"));
        };
        // OpenCode hangs up when the user stops the turn.
        let hung_up = async {
            let mut rest = [0; 256];
            while !matches!(stream.read(&mut rest).await, Ok(0) | Err(_)) {}
            "OpenCode tool request was aborted".to_owned()
        };
        let stop = std::pin::pin!(hung_up);
        let called = hosted
            .connection
            .call_tool(&hosted.name, &request.body, stop);
        match called.await {
            Ok(mut result) => {
                let shown = result["content"].as_array().is_some_and(|c| !c.is_empty());
                if !shown {
                    let details = &result["structuredContent"];
                    result["content"] = if details.is_null() {
                        json!([])
                    } else {
                        json!([{"type": "text", "text": details.to_string()}])
                    };
                }
                (200, result)
            }
            Err(error) => refusal(500, error),
        }
    }
}

struct Request {
    method: String,
    path: String,
    token: Option<String>,
    body: Value,
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> Result<Request, Answer> {
    let malformed = || refusal(400, "Malformed request");
    let mut line = String::new();
    let head = stream.take(2 * MAX_REQUEST_BYTES as u64);
    let mut head = BufReader::new(head);
    head.read_line(&mut line).await.map_err(|_| malformed())?;
    let mut words = line.split_whitespace();
    let (Some(method), Some(path)) = (words.next(), words.next()) else {
        return Err(malformed());
    };
    let (method, path) = (method.to_owned(), path.to_owned());
    let (mut token, mut length) = (None, 0);
    loop {
        line.clear();
        let read = head.read_line(&mut line).await.map_err(|_| malformed())?;
        if read == 0 {
            return Err(malformed());
        }
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "authorization" => token = value.strip_prefix("Bearer ").map(str::to_owned),
            "content-length" => length = value.parse().map_err(|_| malformed())?,
            _ => {}
        }
    }
    if length > MAX_REQUEST_BYTES {
        return Err(refusal(413, "OpenCode bridge request body is too large"));
    }
    let mut body = vec![0; length];
    head.read_exact(&mut body).await.map_err(|_| malformed())?;
    let body = match body.is_empty() {
        true => json!({}),
        false => serde_json::from_slice(&body)
            .map_err(|_| refusal(400, "Malformed JSON request body"))?,
    };
    Ok(Request {
        method,
        path,
        token,
        body,
    })
}

fn url_decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let hex = tail.get(..2).filter(|_| *first == b'%');
        let hex = hex.and_then(|hex| std::str::from_utf8(hex).ok());
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            None => {
                bytes.push(*first);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
