use super::{AgentService, AgentServiceInner, ClaudeAgentSession, StoredAgentRecord};
use crate::services::paseo_tools::{self, ToolCaller, ToolContext};
use paseo_agent::{ClaudeCommandSpec, ClaudeError, SdkMcpHandler};
use serde_json::{Value, json};
use std::{pin::Pin, sync::Arc};

impl AgentService {
    pub(crate) fn set_paseo_mcp(&self, ctx: ToolContext) {
        let _ = self.inner.paseo_mcp.set(ctx);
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
    if let Some(mcp) = inner.paseo_mcp.get()
        && !mcp.config().claude_paseo_tools().await.is_empty()
    {
        let handler = Paseo {
            ctx: mcp.clone(),
            caller: ToolCaller {
                agent_id: agent_id.into(),
                cwd: cwd.into(),
                provider_id: "claude",
                workspace_id: workspace_id.map(str::to_owned),
            },
        };
        return ClaudeAgentSession::start_with_sdk_mcp(spec, Some(Arc::new(handler))).await;
    }
    ClaudeAgentSession::start(spec).await
}

struct Paseo {
    ctx: ToolContext,
    caller: ToolCaller,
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
                "tools/list" => json!({"tools":self.ctx.config().claude_paseo_tools().await}),
                "tools/call" => {
                    let name = params["name"].as_str().unwrap_or_default();
                    let tools = self.ctx.config().claude_paseo_tools().await;
                    let output = if tools.iter().any(|tool| tool.name == name) {
                        let args = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        paseo_tools::call(&self.ctx, &self.caller, name, args).await
                    } else {
                        None
                    };
                    match output {
                        None => {
                            return Some(json!({
                                "jsonrpc":"2.0", "id":id,
                                "error":{"code":-32602,"message":format!("Tool {name} not found")}
                            }));
                        }
                        Some(Err(message)) => {
                            json!({"content":[{"type":"text","text":message}],"isError":true})
                        }
                        Some(Ok(output)) => {
                            let mut result =
                                json!({"content":output.content,"isError":output.is_error});
                            if !output.structured_content.is_null() {
                                result["structuredContent"] = output.structured_content;
                            }
                            result
                        }
                    }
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
