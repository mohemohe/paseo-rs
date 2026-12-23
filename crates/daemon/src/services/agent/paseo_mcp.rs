use super::{AgentService, AgentServiceInner, ClaudeAgentSession, StoredAgentRecord};
use crate::services::paseo_tools::{
    ToolCaller, ToolContext, ToolScope,
    mcp::{McpServerInfo, handle_mcp_message},
};
use paseo_agent::{ClaudeCommandSpec, ClaudeError, SdkMcpHandler};
use serde_json::{Map, Value};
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
    // Like upstream, allow wrappers that report no version.
    let takes_servers = version
        .and_then(paseo_agent::parse_claude_code_version)
        .is_none_or(|v| v >= [2, 1, 326]);
    let mut servers = configured_servers(record);
    // The user's own server of this name replaces the built-in one, even where it is skipped.
    let own_paseo = servers.contains_key(SDK_SERVER_INFO.name);
    let mut warning = None;
    if !takes_servers && !servers.is_empty() {
        warning = Some(skipped_servers_warning(&servers, version));
        tracing::warn!(
            agent_id = %record.id,
            servers = ?servers.keys().collect::<Vec<_>>(),
            version,
            "skipping configured MCP servers: Claude Code 2.1.326 or later is required"
        );
        servers.clear();
    }
    let mut handler: Option<Arc<dyn SdkMcpHandler>> = None;
    if let Some(mcp) = inner.paseo_mcp.get() {
        mcp.plugin_tools
            .open(record, reason)
            .await
            .map_err(|message| ClaudeError::Io {
                operation: "open plugin tools",
                kind: std::io::ErrorKind::Other,
                message,
            })?;
        if !own_paseo
            && mcp
                .config()
                .offers_paseo_mcp(&record.id, &record.provider)
                .await
        {
            let password = &mcp.config().password;
            if password.configured()
                && takes_servers
                && let Some(Value::Object(paseo)) = password.runtime_mcp_servers(&record.id)
            {
                servers.extend(paseo);
            } else {
                handler = Some(Arc::new(Paseo {
                    ctx: mcp.clone(),
                    scope: ToolScope::Agent(ToolCaller {
                        agent_id: record.id.clone(),
                        cwd: record.cwd.clone(),
                        provider_id: record.provider.clone(),
                        workspace_id: record.workspace_id.clone(),
                    }),
                }));
            }
        }
    }
    let servers = (!servers.is_empty()).then_some(Value::Object(servers));
    let mut session = ClaudeAgentSession::start_with_mcp(spec, handler, servers).await?;
    if let Some(warning) = warning {
        session.warn(warning);
    }
    Ok(session)
}

/// Upstream `formatSkippedExternalMcpServersWarning`.
fn skipped_servers_warning(servers: &Map<String, Value>, version: Option<&str>) -> String {
    let mut names: Vec<_> = servers.keys().map(|name| format!("'{name}'")).collect();
    names.sort();
    let (plural, pronoun) = if names.len() == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    let version = version
        .and_then(paseo_agent::parse_claude_code_version)
        .map_or_else(
            || "this Claude Code binary".to_owned(),
            |[major, minor, patch]| format!("Claude Code {major}.{minor}.{patch}"),
        );
    format!(
        "Skipped external MCP server{plural} {} because {version} is older than 2.1.326. Update Claude Code to 2.1.326 or later to re-enable {pronoun}.",
        names.join(", ")
    )
}

/// The `mcpServers` the agent was created with.
pub(super) fn configured_servers(record: &StoredAgentRecord) -> Map<String, Value> {
    record
        .config
        .as_option()
        .and_then(|config| config.mcp_servers.as_option())
        .into_iter()
        .flatten()
        .map(|(name, config)| (name.clone(), config.clone()))
        .collect()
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
    /// Where processes on this machine reach the daemon without credentials of their own.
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
