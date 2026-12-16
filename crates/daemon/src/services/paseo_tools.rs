//! Each family exports pub(super) fn definitions() -> Vec<ToolDefinition> and
//! pub(super) async fn call(ctx: &ToolContext, caller: &ToolCaller, name: &str,
//! args: Value) -> Option<ToolResult>. Return None for unowned names, otherwise
//! Some(handler(...).await). See workspaces for an object schema. Add fields
//! under properties with types and descriptions, and required names in required.
//! In handlers use parse_args::<Args>(args)? with camelCase serde fields and
//! ctx.check_server_id(args.server_id.as_deref())? for host-aware tools.
//! Trust caller for session identity. Use ctx.agent()?, ctx.workspace()?,
//! ctx.schedule()?, ctx.config(), ctx.browser() and ctx.server_id().
//! Return Ok(ToolOutput::structured(json!(...))) or Err(message) for a tool error.
mod agent_messaging;
mod agents;
mod browser;
mod providers;
mod schedules;
mod workspaces;

use super::{
    AgentService, WorkspaceService, browser::BrowserToolsBroker, daemon_config::DaemonConfigStore,
    schedule::service::ScheduleService,
};
use serde_json::{Value, json};
use std::sync::{Arc, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Reserved groups without registered tools.
pub(crate) enum ToolGroup {
    Orchestration,
    Schedules,
    ChangeRequests,
    Browser,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolDefinition {
    pub name: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<&'static str>,
    pub description: &'static str,
    #[serde(skip)]
    pub group: ToolGroup,
    pub input_schema: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolCaller {
    pub agent_id: String,
    pub cwd: String,
    pub workspace_id: Option<String>,
    #[allow(dead_code)]
    pub provider_id: &'static str,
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

// Both the workspace handle and schedule runner own the agent service,
// which in turn owns the sessions holding this context.
#[derive(Clone)]
pub(crate) struct ToolContext {
    pub(super) workspace: Weak<WorkspaceService>,
    pub(super) schedule: Weak<ScheduleService>,
    pub(super) config: DaemonConfigStore,
    pub(super) browser: BrowserToolsBroker,
    pub(super) info: Arc<paseo_protocol::ServerInfoStatusPayload>,
}

const SHUTDOWN: &str = "daemon is shutting down";

impl ToolContext {
    pub fn workspace(&self) -> Result<Arc<WorkspaceService>, String> {
        self.workspace.upgrade().ok_or_else(|| SHUTDOWN.into())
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
    pub fn check_server_id(&self, id: Option<&str>) -> Result<(), String> {
        if let Some(id) = id
            && id != self.server_id()
        {
            return Err(format!(
                "Remote hosts are not supported by this daemon: {id}"
            ));
        }
        Ok(())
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

pub(crate) fn definitions() -> Vec<ToolDefinition> {
    let mut tools = agents::definitions();
    tools.extend(agent_messaging::definitions());
    tools.extend(providers::definitions());
    tools.extend(workspaces::definitions());
    tools.extend(schedules::definitions());
    tools.extend(browser::definitions());
    tools
}

pub(crate) async fn call(
    ctx: &ToolContext,
    caller: &ToolCaller,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    let mut result = dispatch(ctx, caller, name, args).await?;
    if matches!(
        name,
        "create_agent"
            | "create_workspace"
            | "list_workspaces"
            | "inspect_workspace"
            | "update_workspace"
            | "send_agent_prompt"
            | "get_agent_status"
            | "get_agent_activity"
            | "list_agents"
    ) && let Ok(output) = &mut result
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
    caller: &ToolCaller,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    if name.starts_with("browser_") {
        return browser::call(ctx, caller, name, args).await;
    }
    if let Some(result) = agents::call(ctx, caller, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = agent_messaging::call(ctx, caller, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = providers::call(ctx, caller, name, args.clone()).await {
        return Some(result);
    }
    if let Some(result) = workspaces::call(ctx, caller, name, args.clone()).await {
        return Some(result);
    }
    schedules::call(ctx, caller, name, args).await
}

#[cfg(test)]
mod tests {
    use super::*;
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
