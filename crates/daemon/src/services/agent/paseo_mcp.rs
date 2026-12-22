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
    version: Option<&str>,
) -> Result<ClaudeAgentSession, ClaudeError> {
    let Some(mcp) = inner.paseo_mcp.get() else {
        return ClaudeAgentSession::start(spec).await;
    };
    mcp.plugin_tools.open(record, reason).await;
    if mcp.config().should_start_claude_paseo_mcp().await {
        let password = &mcp.config().password;
        if password.configured()
            // Like upstream, allow wrappers that report no version.
            && version
                .and_then(paseo_agent::parse_claude_code_version)
                .is_none_or(|v| v >= [2, 1, 326])
            && let Some(servers) = password.runtime_mcp_servers(&record.id)
        {
            return ClaudeAgentSession::start_with_http_mcp(spec, servers).await;
        }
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

impl super::super::password::PasswordStore {
    /// Where processes on this machine reach the main listener without credentials of their own.
    pub(in crate::services) fn loopback_addr(&self) -> Option<std::net::SocketAddr> {
        let mut addr = *self.mcp_addr.get()?;
        if addr.ip().is_unspecified() {
            addr.set_ip(if addr.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        addr.ip().is_loopback().then_some(addr)
    }

    pub(in crate::services) fn runtime_mcp_servers(&self, agent_id: &str) -> Option<Value> {
        let addr = self.loopback_addr()?;
        Some(serde_json::json!({
            "paseo": {
                "type": "http",
                "url": format!("http://{addr}/mcp/agents?callerAgentId={agent_id}"),
                "headers": {"Authorization": format!("Bearer {}", self.mcp_token)}
            }
        }))
    }
}
