use super::{AgentService, AgentServiceInner, ClaudeAgentSession, StoredAgentRecord};
use crate::services::paseo_tools::{
    ToolCaller, ToolContext, ToolScope,
    mcp::{McpServerInfo, handle_mcp_message},
};
use paseo_agent::{ClaudeCommandSpec, ClaudeError, SdkMcpHandler};
use serde_json::Value;
use std::{pin::Pin, sync::Arc};

impl AgentService {
    pub(crate) async fn tool_record(&self, id: &str) -> Result<Option<StoredAgentRecord>, String> {
        super::lookup_agent_record(&self.inner, id).await
    }

    pub(crate) fn set_paseo_mcp(&self, ctx: ToolContext) {
        let _ = self.inner.paseo_mcp.set(ctx);
    }
}

pub(super) async fn start(
    inner: &AgentServiceInner,
    spec: ClaudeCommandSpec,
    record: &StoredAgentRecord,
    reason: &'static str,
) -> Result<ClaudeAgentSession, ClaudeError> {
    let Some(mcp) = inner.paseo_mcp.get() else {
        return ClaudeAgentSession::start(spec).await;
    };
    let attached = mcp.plugin_tools.open(record, reason).await;
    if mcp.config().should_start_claude_paseo_mcp(attached).await {
        let handler = Paseo {
            ctx: mcp.clone(),
            scope: ToolScope::Agent(ToolCaller {
                agent_id: record.id.clone(),
                cwd: record.cwd.clone(),
                provider_id: "claude",
                workspace_id: record.workspace_id.clone(),
            }),
        };
        return ClaudeAgentSession::start_with_sdk_mcp(spec, Some(Arc::new(handler))).await;
    }
    ClaudeAgentSession::start(spec).await
}

struct Paseo {
    ctx: ToolContext,
    scope: ToolScope,
}

const SDK_SERVER_INFO: McpServerInfo = McpServerInfo {
    name: "paseo",
    version: env!("CARGO_PKG_VERSION"),
};

impl SdkMcpHandler for Paseo {
    fn server_name(&self) -> &str {
        SDK_SERVER_INFO.name
    }

    fn handle(&self, message: Value) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>> {
        Box::pin(handle_mcp_message(
            &self.ctx,
            &self.scope,
            &SDK_SERVER_INFO,
            message,
        ))
    }
}
