use super::{AgentService, AgentServiceInner, ClaudeAgentSession, StoredAgentRecord};
use crate::services::mcp_server::{base64url_encode, hmac_sha256};
use crate::services::paseo_tools::plugin_tools::PluginLaunch;
use crate::services::paseo_tools::{
    ToolCaller, ToolContext, ToolScope,
    mcp::{McpServerInfo, handle_mcp_message},
};
use crate::services::plugin::SessionCapabilities;
use paseo_agent::providers::ProviderKind;
use paseo_agent::{ClaudeCommandSpec, ClaudeError, SdkMcpHandler};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, pin::Pin, sync::Arc};

impl AgentService {
    pub(crate) async fn tool_record(&self, id: &str) -> Result<Option<StoredAgentRecord>, String> {
        super::lookup_agent_record(&self.inner, id).await
    }

    pub(crate) fn set_paseo_mcp(&self, ctx: ToolContext) {
        let _ = self.inner.paseo_mcp.set(ctx);
    }
}

/// Lets the plugins see an agent before it launches. The caller closes the plugins' side again
/// when the launch fails.
pub(super) async fn open(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    reason: &'static str,
    kind: ProviderKind,
    options: &BTreeMap<String, Value>,
) -> Result<PluginLaunch, String> {
    let Some(mcp) = inner.paseo_mcp.get() else {
        return Ok(PluginLaunch::without_plugins(record));
    };
    let disabled = mcp.config().paseo_catalog(&agent_scope(record)).await.1;
    // Without MCP an ACP agent gets no tools either.
    let refuses_mcp = options.get("supportsMcpServers") == Some(&Value::Bool(false));
    let capabilities = SessionCapabilities {
        tools: disabled.is_some() && record.internal != Some(true) && !refuses_mcp,
        disabled_tools: disabled.unwrap_or_default(),
        append_system_prompt: !matches!(kind, ProviderKind::Copilot | ProviderKind::GenericAcp),
        mcp_servers: kind != ProviderKind::Pi && !refuses_mcp,
    };
    mcp.plugin_tools.open(record, reason, capabilities).await
}

/// The environment that an agent's provider has, or would have, to read what it stored.
pub(super) async fn provider_env(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
) -> Result<BTreeMap<String, String>, String> {
    let Some(mcp) = inner.paseo_mcp.get() else {
        return Ok(record.launch_env.clone().unwrap_or_default());
    };
    let disabled = mcp.config().paseo_catalog(&agent_scope(record)).await.1;
    mcp.plugin_tools
        .env(record, disabled.unwrap_or_default())
        .await
}

/// Whether the plugins changed in a way that only a new launch of the agent's provider shows.
pub(super) async fn launch_is_stale(inner: &AgentServiceInner, agent_id: &str) -> bool {
    match inner.paseo_mcp.get() {
        Some(mcp) => mcp.plugin_tools.is_stale(mcp, agent_id).await,
        None => false,
    }
}

/// Drops what the plugins attached to an agent whose launch failed.
pub(super) async fn launch_failed(inner: &AgentServiceInner, agent_id: &str) {
    if let Some(mcp) = inner.paseo_mcp.get() {
        mcp.plugin_tools.detach(agent_id).await;
    }
}

/// Upstream `agentIdentityEnv`, how the `paseo` CLI inside an agent knows whose it is.
pub(super) fn identity_env(record: &StoredAgentRecord) -> impl Iterator<Item = (String, String)> {
    [
        ("PASEO_AGENT_ID", Some(&record.id)),
        ("PASEO_AGENT_CWD", Some(&record.cwd)),
        ("PASEO_WORKSPACE_ID", record.workspace_id.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?.clone())))
}

fn agent_scope(record: &StoredAgentRecord) -> ToolScope {
    ToolScope::Agent(ToolCaller {
        agent_id: record.id.clone(),
        cwd: record.cwd.clone(),
        provider_id: record.provider.clone(),
        workspace_id: record.workspace_id.clone(),
    })
}

fn plugin_error(message: String) -> ClaudeError {
    ClaudeError::Io {
        operation: "open plugin tools",
        kind: std::io::ErrorKind::Other,
        message,
    }
}

pub(super) async fn start(
    inner: &AgentServiceInner,
    spec: ClaudeCommandSpec,
    record: &StoredAgentRecord,
    reason: &'static str,
    version: Option<&str>,
) -> Result<ClaudeAgentSession, ClaudeError> {
    let opened = open(
        inner,
        record,
        reason,
        ProviderKind::Claude,
        &BTreeMap::new(),
    )
    .await
    .map_err(plugin_error)?;
    let started = launch(inner, spec, record, version, opened).await;
    if started.is_err() {
        launch_failed(inner, &record.id).await;
    }
    started
}

async fn launch(
    inner: &AgentServiceInner,
    mut spec: ClaudeCommandSpec,
    record: &StoredAgentRecord,
    version: Option<&str>,
    opened: PluginLaunch,
) -> Result<ClaudeAgentSession, ClaudeError> {
    let dropped: Vec<_> = record
        .launch_env
        .iter()
        .flat_map(|env| env.keys())
        .filter(|name| !opened.launch.env.contains_key(*name))
        .collect();
    if !dropped.is_empty() {
        // The provider's own value was behind the one the plugins dropped.
        let provider = super::claude_provider_for(inner, &record.provider)
            .await
            .map_err(plugin_error)?;
        let configured = provider.env.unwrap_or_default();
        for name in dropped {
            match configured.get(name) {
                Some(value) => spec.env.insert(name.clone(), value.clone()),
                None => spec.env.remove(name),
            };
        }
    }
    spec.env.extend(opened.launch.env.clone());
    spec.env.extend(identity_env(record));
    if let Some(prompt) = opened.system_prompt() {
        spec.append_system_prompt(&prompt);
    }
    spec.wrap = opened.launch.wrap.clone();
    // Like upstream, allow wrappers that report no version.
    let takes_servers = version
        .and_then(paseo_agent::parse_claude_code_version)
        .is_none_or(|v| v >= [2, 1, 326]);
    let mut servers = configured_servers(record);
    // The user's own server of this name replaces the built-in one, even where it is skipped.
    let own_paseo = servers.contains_key(SDK_SERVER_INFO.name);
    let plugin_servers: Vec<_> = opened
        .mcp_servers(|name| servers.contains_key(name))
        .map_err(plugin_error)?
        .collect();
    spec.mcp_server_names
        .extend(plugin_servers.iter().map(|(name, _)| name.clone()));
    servers.extend(plugin_servers);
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
    if !own_paseo
        && let Some(mcp) = inner.paseo_mcp.get()
        && mcp
            .config()
            .offers_paseo_mcp(&record.id, &record.provider)
            .await
    {
        let password = &mcp.config().password;
        if password.access.is_protected()
            && takes_servers
            && let Some(Value::Object(paseo)) = password.runtime_mcp_servers(&record.id)
        {
            servers.extend(paseo);
        } else {
            handler = Some(Arc::new(Paseo {
                ctx: mcp.clone(),
                scope: agent_scope(record),
            }));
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

    /// A token that only speaks for this agent, until the daemon stops.
    pub(crate) fn agent_mcp_token(&self, agent_id: &str) -> String {
        let signature = hmac_sha256(&self.mcp_key, agent_id.as_bytes());
        format!("{agent_id}.{}", base64url_encode(&signature))
    }

    /// The agent an own token belongs to.
    pub(in crate::services) fn agent_of_mcp_token<'a>(&self, token: &'a str) -> Option<&'a str> {
        let (agent_id, _) = token.rsplit_once('.')?;
        paseo_core::auth::tokens_equal(&self.agent_mcp_token(agent_id), token).then_some(agent_id)
    }

    pub(in crate::services) fn runtime_mcp_servers(&self, agent_id: &str) -> Option<Value> {
        let addr = self.loopback_addr()?;
        Some(serde_json::json!({
            "paseo": {
                "type": "http",
                "url": format!("http://{addr}/_internal/mcp/agents?callerAgentId={agent_id}"),
                "headers": {"Authorization": format!("Bearer {}", self.agent_mcp_token(agent_id))}
            }
        }))
    }
}
