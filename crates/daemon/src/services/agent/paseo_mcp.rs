use super::{AgentService, AgentServiceInner, ClaudeAgentSession, StoredAgentRecord};
use crate::services::{
    browser::BrowserToolsBroker,
    browser_tools::{self, BrowserToolCaller},
    daemon_config::DaemonConfigStore,
};
use paseo_agent::{ClaudeCommandSpec, ClaudeError, SdkMcpHandler};
use serde_json::{Value, json};
use std::{pin::Pin, sync::Arc};

pub(super) struct BrowserMcp {
    broker: BrowserToolsBroker,
    config: DaemonConfigStore,
}

impl AgentService {
    pub(crate) fn set_browser_mcp(&self, broker: BrowserToolsBroker, config: DaemonConfigStore) {
        let _ = self.inner.browser_mcp.set(BrowserMcp { broker, config });
    }
}

pub(super) async fn start_for_record(
    inner: &AgentServiceInner,
    spec: ClaudeCommandSpec,
    record: &StoredAgentRecord,
) -> Result<ClaudeAgentSession, ClaudeError> {
    start(
        inner,
        spec,
        &record.id,
        &record.cwd,
        record.workspace_id.as_deref(),
    )
    .await
}

pub(super) async fn start(
    inner: &AgentServiceInner,
    spec: ClaudeCommandSpec,
    agent_id: &str,
    cwd: &str,
    workspace_id: Option<&str>,
) -> Result<ClaudeAgentSession, ClaudeError> {
    if let Some(mcp) = inner.browser_mcp.get()
        && !mcp.config.claude_browser_tools().await.is_empty()
    {
        let handler = Paseo {
            config: mcp.config.clone(),
            broker: mcp.broker.clone(),
            caller: BrowserToolCaller {
                agent_id: agent_id.into(),
                cwd: Some(cwd.into()),
                workspace_id: workspace_id.map(str::to_owned),
            },
        };
        return ClaudeAgentSession::start_with_sdk_mcp(spec, Some(Arc::new(handler))).await;
    }
    ClaudeAgentSession::start(spec).await
}

struct Paseo {
    config: DaemonConfigStore,
    broker: BrowserToolsBroker,
    caller: BrowserToolCaller,
}

impl SdkMcpHandler for Paseo {
    fn server_name(&self) -> &str {
        "paseo"
    }

    fn handle(&self, message: Value) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>> {
        Box::pin(async move {
            let id = message.get("id")?;
            let params = &message["params"];
            let result = match message["method"].as_str()? {
                "initialize" => json!({
                    "protocolVersion": params["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name":self.server_name(),"version":env!("CARGO_PKG_VERSION")}
                }),
                "notifications/initialized" => return None,
                "ping" => json!({}),
                "tools/list" => {
                    let tools: Vec<_> = self.config.claude_browser_tools().await.into_iter().map(|tool| json!({
                        "name":tool.name, "description":tool.description, "inputSchema":tool.input_schema
                    })).collect();
                    json!({"tools":tools})
                }
                "tools/call" => {
                    let name = params["name"].as_str().unwrap_or_default();
                    let tools = self.config.claude_browser_tools().await;
                    if !tools.iter().any(|tool| tool.name == name) {
                        return Some(json!({
                            "jsonrpc":"2.0", "id":id,
                            "error":{"code":-32602,"message":format!("Tool {name} not found")}
                        }));
                    }
                    let output = browser_tools::call(
                        &self.broker,
                        &self.caller,
                        name,
                        params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    )
                    .await;
                    let mut result = json!({"content":output.content,"isError":output.is_error});
                    if !output.structured_content.is_null() {
                        result["structuredContent"] = output.structured_content;
                    }
                    result
                }
                _ => {
                    return Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                    );
                }
            };
            Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
        })
    }
}
