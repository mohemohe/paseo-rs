//! Tools that Paseo runs for an OMP session: those of its MCP servers and Paseo's own. OMP cannot
//! load an MCP server for one session (upstream `mcp-bridge.ts` and `host-tools.ts`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::McpToolIdentity;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use super::super::common::is_paseo_mcp;
use super::super::mcp_client::{McpConnection, McpServer};
use super::super::session::ProviderLaunchSpec;
use super::super::stdio_rpc::JsonlRpcProcess;

const CALL_TIMEOUT: Duration = Duration::from_secs(60);

struct HostTool {
    connection: Arc<McpConnection>,
    name: String,
    /// `None` for Paseo's own tools, which OMP knows by their plain names.
    server: Option<String>,
}

#[derive(Default)]
pub(super) struct HostTools {
    tools: HashMap<String, HostTool>,
    definitions: Vec<Value>,
    connections: Vec<Arc<McpConnection>>,
    /// Drops the sender of a call to stop it.
    running: Mutex<HashMap<String, oneshot::Sender<()>>>,
}

impl HostTools {
    /// Connects to the servers of the session. One that fails leaves the others usable.
    pub(super) async fn connect(spec: &ProviderLaunchSpec) -> Self {
        let connecting: Vec<_> = spec
            .mcp_servers
            .iter()
            .map(|(name, config)| {
                let server = McpServer {
                    name: name.clone(),
                    config: config.clone(),
                    cwd: spec.cwd.clone(),
                    env: spec.env.clone(),
                    wrap: spec.launch_wrap.clone(),
                    client_name: "paseo-omp-mcp",
                };
                let own = is_paseo_mcp(config);
                let task = tokio::spawn(McpConnection::connect(server));
                (name.clone(), own, task)
            })
            .collect();
        let mut host = Self::default();
        for (server, own, task) in connecting {
            let connection = match task.await {
                Ok(Ok(connection)) => Arc::new(connection),
                Ok(Err(error)) => {
                    eprintln!("MCP server {server} is unavailable to OMP: {error}");
                    continue;
                }
                Err(_) => continue,
            };
            for tool in &connection.tools {
                let (name, label, description) = if own {
                    let label = tool.title.clone();
                    (tool.name.clone(), label, tool.description.clone())
                } else {
                    let description = match tool.description.as_str() {
                        "" => format!("{} from {server}", tool.name),
                        description => description.to_owned(),
                    };
                    let label = format!("{server} / {}", tool.name);
                    (host_name(&server, &tool.name), Some(label), description)
                };
                let mut definition = json!({
                    "name": name,
                    "description": description,
                    "loadMode": "essential",
                    "parameters": tool.input_schema,
                });
                if let Some(label) = label {
                    definition["label"] = json!(label);
                }
                host.definitions.push(definition);
                let tool = HostTool {
                    connection: connection.clone(),
                    name: tool.name.clone(),
                    server: (!own).then(|| server.clone()),
                };
                host.tools.insert(name, tool);
            }
            host.connections.push(connection);
        }
        host
    }

    pub(super) fn definitions(&self) -> &[Value] {
        &self.definitions
    }

    /// The server and tool behind each name OMP uses.
    pub(super) fn identities(&self) -> HashMap<String, McpToolIdentity> {
        self.tools
            .iter()
            .filter_map(|(name, tool)| {
                let identity = McpToolIdentity {
                    server: tool.server.clone()?,
                    tool: tool.name.clone(),
                };
                Some((name.clone(), identity))
            })
            .collect()
    }

    /// Runs or stops a call that OMP asks for. Returns whether the event was one.
    pub(super) fn handle(self: &Arc<Self>, event: &Value, rpc: &Arc<JsonlRpcProcess>) -> bool {
        match event["type"].as_str() {
            Some("host_tool_call") => {
                let id = event["id"].as_str().unwrap_or_default().to_owned();
                let (stop, stopped) = oneshot::channel();
                self.running().insert(id.clone(), stop);
                let (host, rpc, event) = (self.clone(), rpc.clone(), event.clone());
                tokio::spawn(async move {
                    let result = host.call(&event, stopped).await;
                    // OMP does not wait for a call it cancelled.
                    if host.running().remove(&id).is_some() {
                        let _ = rpc.send_raw(&tool_result(&id, result)).await;
                    }
                });
                true
            }
            Some("host_tool_cancel") => {
                let target = event["targetId"].as_str().unwrap_or_default();
                self.running().remove(target);
                true
            }
            Some("host_tool_update") => true,
            _ => false,
        }
    }

    async fn call(&self, event: &Value, stopped: oneshot::Receiver<()>) -> Result<Value, String> {
        let name = event["toolName"].as_str().unwrap_or_default();
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| format!("Unknown host tool: {name}"))?;
        let stop = async {
            let cancelled = async {
                let _ = stopped.await;
                "Cancelled".to_owned()
            };
            if tool.server.is_none() {
                // Paseo's own tools can wait for an agent.
                return cancelled.await;
            }
            tokio::time::timeout(CALL_TIMEOUT, cancelled)
                .await
                .unwrap_or_else(|_| "Request timed out".to_owned())
        };
        let args = &event["arguments"];
        let stop = std::pin::pin!(stop);
        tool.connection.call_tool(&tool.name, args, stop).await
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<String, oneshot::Sender<()>>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) async fn close(&self) {
        self.running().clear();
        for connection in &self.connections {
            connection.close().await;
        }
    }
}

/// The name OMP gives a server's tool. 64 characters fit the limits of the models it can reach.
fn host_name(server: &str, tool: &str) -> String {
    let digest = Sha256::digest(format!("{server}\0{tool}"));
    let hash: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    let clean = |name: &str, length: usize| -> String {
        name.chars()
            .map(|c| match c {
                'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '-' => c,
                _ => '_',
            })
            .take(length)
            .collect()
    };
    format!("mcp_{}__{}_{hash}", clean(server, 20), clean(tool, 25))
}

fn tool_result(id: &str, result: Result<Value, String>) -> Value {
    let mut output = Map::new();
    let mut content = json!([]);
    let is_error = match result {
        Ok(mut result) => {
            if result["content"].is_array() {
                content = result["content"].take();
            }
            if let Some(details) = result.get("structuredContent").filter(|v| !v.is_null()) {
                if content == json!([]) {
                    content = json!([{"type": "text", "text": details.to_string()}]);
                }
                output.insert("details".to_owned(), details.clone());
            }
            result["isError"].as_bool()
        }
        Err(error) => {
            content = json!([{"type": "text", "text": error}]);
            output.insert("details".to_owned(), json!({}));
            Some(true)
        }
    };
    output.insert("content".to_owned(), content);
    let mut reply = json!({"type": "host_tool_result", "id": id});
    if let Some(is_error) = is_error {
        output.insert("isError".to_owned(), json!(is_error));
        reply["isError"] = json!(is_error);
    }
    reply["result"] = Value::Object(output);
    reply
}
