//! Each family exports definitions (taking top_level for scope-specific schemas) and
//! pub(super) async fn call(ctx: &ToolContext, scope: &ToolScope, name: &str,
//! args: Value) -> Option<ToolResult>. Return None for unowned names, otherwise
//! Some(handler(...).await). See workspaces for an object schema. Add fields
//! under properties with types and descriptions, and required names in required.
//! In handlers use parse_args::<Args>(args)? with camelCase serde fields and
//! list the tool in HOST_TOOLS when hosts.rs can run it on another host.
//! Trust scope for session identity. Use ctx.agent()?, ctx.workspace()?,
//! ctx.schedule()?, ctx.config(), ctx.browser() and ctx.server_id().
//! Return Ok(ToolOutput::structured(json!(...))) or Err(message) for a tool error.
mod agent_messaging;
mod agents;
mod browser;
mod change_requests;
mod hosts;
pub(crate) mod mcp;
pub(super) mod plugin_tools;
mod providers;
mod schedules;
mod terminals;
mod workspaces;

use super::{
    AgentService, WorkspaceService, browser::BrowserToolsBroker,
    connected_hosts::ConnectedHostsService, daemon_config::DaemonConfigStore,
    schedule::service::ScheduleService,
};
use paseo_protocol::DaemonPermission;
use serde_json::{Value, json};
use std::sync::{Arc, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolGroup {
    Orchestration,
    Schedules,
    ChangeRequests,
    Browser,
    Plugin,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolDefinition<T = &'static str> {
    pub name: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<T>,
    pub description: T,
    #[serde(skip)]
    pub group: ToolGroup,
    #[serde(skip)]
    pub agent_only: bool,
    pub input_schema: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolCaller {
    pub agent_id: String,
    pub cwd: String,
    pub workspace_id: Option<String>,
    pub provider_id: String,
}

#[derive(Clone, Debug)]
pub(crate) enum ToolScope {
    /// The caller is a known agent.
    Agent(ToolCaller),
    /// callerAgentId was supplied but did not resolve to a known agent.
    #[allow(dead_code)] // Constructed by external MCP transports.
    UnknownAgent(String),
    /// External MCP client with no callerAgentId.
    #[allow(dead_code)]
    TopLevel,
    /// A client of the MCP Server, which sees the tools these permissions allow.
    Granted(Arc<[DaemonPermission]>),
}

impl ToolScope {
    fn caller(&self) -> Option<&ToolCaller> {
        match self {
            Self::Agent(caller) => Some(caller),
            Self::UnknownAgent(_) | Self::TopLevel | Self::Granted(_) => None,
        }
    }

    fn resolved_caller(&self) -> Result<Option<&ToolCaller>, String> {
        match self {
            Self::UnknownAgent(id) => Err(format!("Parent agent {id} not found")),
            _ => Ok(self.caller()),
        }
    }

    fn require(&self, tool: &str) -> Result<&ToolCaller, String> {
        self.resolved_caller()?.ok_or_else(|| match tool {
            "delete_heartbeat" => "Heartbeat operations require an agent-scoped session".into(),
            _ => format!("{tool} requires an agent-scoped session"),
        })
    }

    fn resolve_cwd(&self, input: Option<&str>) -> Result<String, String> {
        let path = input.map(str::trim).filter(|s| !s.is_empty());
        let Some(caller) = self.resolved_caller()? else {
            return Ok(paseo_core::workspace_provisioning::expand_tilde(
                path.ok_or("cwd is required")?,
            ));
        };
        Ok(path
            .map(|s| caller.resolve_path(s))
            .unwrap_or_else(|| caller.cwd.clone()))
    }
}

impl ToolCaller {
    fn resolve_path(&self, input: &str) -> String {
        let path = paseo_core::workspace_provisioning::expand_tilde(input.trim());
        if std::path::Path::new(&path).is_absolute() {
            return path;
        }
        let joined = std::path::Path::new(&self.cwd).join(path);
        paseo_core::paths::resolve_path_string(&joined.to_string_lossy())
    }
}

#[derive(Clone, Default)]
pub(super) struct WorkspaceTools {
    pub(super) service: Weak<WorkspaceService>,
    pub(super) change_requests: Weak<super::change_requests::ChangeRequestWatches>,
}

// Both the workspace handle and schedule runner own the agent service,
// which in turn owns the sessions holding this context.
#[derive(Clone)]
pub(crate) struct ToolContext {
    pub(super) plugin_tools: plugin_tools::Registry,
    pub(super) workspace: WorkspaceTools,
    pub(super) schedule: Weak<ScheduleService>,
    pub(super) config: DaemonConfigStore,
    pub(super) browser: BrowserToolsBroker,
    pub(super) hosts: Arc<ConnectedHostsService>,
    pub(super) info: Arc<paseo_protocol::ServerInfoStatusPayload>,
}

const SHUTDOWN: &str = "daemon is shutting down";

impl ToolContext {
    pub fn workspace(&self) -> Result<Arc<WorkspaceService>, String> {
        self.workspace
            .service
            .upgrade()
            .ok_or_else(|| SHUTDOWN.into())
    }
    #[allow(dead_code)]
    pub fn agent(&self) -> Result<AgentService, String> {
        self.workspace()?
            .agents
            .clone()
            .ok_or_else(|| SHUTDOWN.into())
    }
    #[allow(dead_code)]
    pub fn schedule(&self) -> Result<Arc<ScheduleService>, String> {
        self.schedule.upgrade().ok_or_else(|| SHUTDOWN.into())
    }
    pub fn config(&self) -> &DaemonConfigStore {
        &self.config
    }
    pub fn browser(&self) -> &BrowserToolsBroker {
        &self.browser
    }
    pub fn server_id(&self) -> &str {
        self.info.server_id.as_str()
    }
    pub(crate) fn hosts(&self) -> &Arc<ConnectedHostsService> {
        &self.hosts
    }
    /// The host a tool is asked to work on, unless that is this one.
    fn other_host(&self, args: &Value) -> Result<Option<String>, String> {
        match args.get("serverId") {
            None => Ok(None),
            Some(Value::String(id)) if !id.is_empty() => {
                Ok((id != self.server_id()).then(|| id.clone()))
            }
            Some(_) => Err("serverId must be a non-empty string".into()),
        }
    }
}

fn parse_args<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("Invalid tool arguments: {e}"))
}

pub(crate) type ToolResult = Result<ToolOutput, String>;

#[derive(Debug)]
pub(crate) struct ToolOutput {
    pub content: Vec<Value>,
    pub structured_content: Value,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn structured(value: Value) -> Self {
        let mut text = String::new();
        if let Some(fields) = value.as_object() {
            for (key, field) in fields {
                if let Some(items) = field.as_array() {
                    text.push_str(&format!("{key}_count={}\n", items.len()));
                }
            }
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&value.to_string());
        Self {
            content: vec![json!({"type":"text","text":text})],
            structured_content: value,
            is_error: false,
        }
    }
}

pub(crate) fn definitions(top_level: bool) -> Vec<ToolDefinition> {
    let mut tools = agents::definitions();
    tools.extend(agent_messaging::definitions(top_level));
    tools.extend(providers::definitions());
    tools.extend(terminals::definitions());
    tools.extend(workspaces::definitions());
    tools.extend(change_requests::definitions());
    tools.extend(schedules::definitions(top_level));
    if top_level {
        tools.retain(|tool| !tool.agent_only);
    } else {
        tools.extend(browser::definitions());
    }
    tools
}

/// What a client of the MCP Server needs to hold to use a tool (upstream `BUILTIN_TOOL_METADATA`).
/// A tool nobody sorted yet needs the most, so a new one is never offered by accident.
pub(crate) fn permission(tool: &str) -> DaemonPermission {
    match tool {
        "list_hosts" | "list_providers" | "list_models" | "list_profiles" | "inspect_provider" => {
            DaemonPermission::DaemonRead
        }
        "list_workspaces"
        | "inspect_workspace"
        | "get_agent_status"
        | "get_agent_activity"
        | "list_agents"
        | "subscribe_agent"
        | "unsubscribe_agent"
        | "list_agent_subscriptions"
        | "list_pending_permissions"
        | "list_workspace_scripts"
        | "list_terminals"
        | "capture_terminal" => DaemonPermission::WorkspaceRead,
        "create_agent"
        | "send_agent_prompt"
        | "cancel_agent"
        | "archive_agent"
        | "kill_agent"
        | "update_agent"
        | "set_agent_mode"
        | "respond_to_permission"
        | "start_workspace_script"
        | "stop_workspace_script"
        | "create_terminal"
        | "kill_terminal"
        | "send_terminal_keys" => DaemonPermission::WorkspaceWrite,
        "create_workspace" | "archive_workspace" | "rename_workspace" | "update_workspace" => {
            DaemonPermission::WorkspaceManage
        }
        _ if tool.contains("schedule") => DaemonPermission::AutomationManage,
        _ => DaemonPermission::DaemonManage,
    }
}

/// The tools that also work on connected hosts. Their results name the host.
const HOST_TOOLS: [&str; 9] = [
    "create_agent",
    "create_workspace",
    "list_workspaces",
    "inspect_workspace",
    "update_workspace",
    "send_agent_prompt",
    "get_agent_status",
    "get_agent_activity",
    "list_agents",
];

pub(crate) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    let host_tool = HOST_TOOLS.contains(&name);
    if host_tool {
        match ctx.other_host(&args) {
            Ok(None) => {}
            Ok(Some(server)) => {
                return Some(Box::pin(hosts::call(ctx, scope, name, &server, args)).await);
            }
            Err(error) => return Some(Err(error)),
        }
    } else if !matches!(name, "subscribe_agent" | "unsubscribe_agent")
        && let Ok(Some(server)) = ctx.other_host(&args)
        && definitions(false).iter().any(|tool| tool.name == name)
    {
        // It would do to this host what was meant for the other one.
        return Some(Err(format!("{name} cannot run on another host: {server}")));
    }
    let mut result = dispatch(ctx, scope, name, args).await?;
    if host_tool
        && let Ok(output) = &mut result
        && !output.is_error
        && let Some(fields) = output.structured_content.as_object_mut()
    {
        fields.insert("serverId".into(), json!(ctx.server_id()));
        *output = ToolOutput::structured(output.structured_content.take());
    }
    Some(result)
}

async fn dispatch(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    if matches!(
        name,
        "subscribe_change_request" | "unsubscribe_change_request"
    ) {
        return Some(change_requests::call(ctx, scope, name, args).await);
    }
    if name.starts_with("browser_") {
        return browser::call(ctx, scope, name, args).await;
    }
    if let Some(result) = agents::call(ctx, scope, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = agent_messaging::call(ctx, scope, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = providers::call(ctx, scope, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = terminals::call(ctx, scope, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = workspaces::call(ctx, scope, name, args.clone()).await {
        return Some(result);
    }
    schedules::call(ctx, scope, name, args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_top_level_tool_is_sorted_by_permission() {
        for tool in definitions(true) {
            assert_ne!(
                permission(tool.name),
                DaemonPermission::DaemonManage,
                "{}",
                tool.name
            );
        }
    }

    #[tokio::test]
    async fn caller_required_before_using_agent_services() {
        let ctx = mcp::test_context();
        for (name, message) in [
            (
                "subscribe_change_request",
                "subscribe_change_request requires an agent-scoped session",
            ),
            (
                "unsubscribe_change_request",
                "unsubscribe_change_request requires an agent-scoped session",
            ),
            (
                "create_heartbeat",
                "create_heartbeat requires an agent-scoped session",
            ),
            (
                "delete_heartbeat",
                "Heartbeat operations require an agent-scoped session",
            ),
            (
                "browser_list_hosts",
                "browser_list_hosts requires an agent-scoped session",
            ),
        ] {
            for (scope, expected) in [
                (ToolScope::TopLevel, message),
                (
                    ToolScope::UnknownAgent("missing".into()),
                    "Parent agent missing not found",
                ),
            ] {
                assert_eq!(
                    call(&ctx, &scope, name, json!({}))
                        .await
                        .unwrap()
                        .unwrap_err(),
                    expected
                );
            }
        }
    }

    #[test]
    fn structured_content_counts_only_top_level_arrays() {
        for (value, prefix) in [
            (
                json!({"a":[],"b":[1,2],"total":2}),
                "a_count=0\nb_count=2\n\n",
            ),
            (json!({"nested":{"items":[]}}), ""),
        ] {
            let output = ToolOutput::structured(value.clone());
            assert_eq!(
                output.content,
                vec![json!({"type":"text","text":format!("{prefix}{value}")})]
            );
            assert_eq!(output.structured_content, value);
            assert!(!output.is_error);
        }
    }
}
