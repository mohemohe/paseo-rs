use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use super::PluginService;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentOpenRequest {
    pub agent_id: String,
    pub workspace_id: Option<String>,
    pub provider: String,
    pub cwd: String,
    pub reason: &'static str,
    pub purpose: &'static str,
    pub title: Option<String>,
    pub background: bool,
    pub labels: BTreeMap<String, String>,
    pub metadata: Map<String, Value>,
    pub capabilities: SessionCapabilities,
    #[serde(flatten)]
    pub launch: AgentLaunch,
}

/// What the session applies of the things a plugin returns.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCapabilities {
    pub tools: bool,
    pub disabled_tools: Vec<String>,
    pub append_system_prompt: bool,
    pub mcp_servers: bool,
}

/// The parts of a launch that each plugin passes on to the next.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentLaunch {
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub append_system_prompt: Vec<String>,
    /// An absolute executable and its arguments that start the agent, or nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wrap: Vec<String>,
}

/// What one plugin returned for a session.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentOpening {
    pub tools: Vec<AgentToolDescriptor>,
    pub mcp_servers: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub launch: AgentLaunch,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginHookAgent {
    pub id: String,
    pub workspace_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub provider: String,
    pub cwd: String,
    pub title: Option<String>,
    pub background: bool,
    pub metadata: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentToolDescriptor {
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct PluginAgentTools {
    pub plugin_id: String,
    pub instance: u64,
    /// What the plugins before it passed on.
    pub input: AgentLaunch,
    pub opening: AgentOpening,
    /// It did not open, or its tools had to go. Opening the session again tells why.
    pub failed: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentToolResult {
    pub text: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub structured_content: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

// ToolOutput uses Value::Null for both missing and explicit null. Keep the
// distinction scoped to this plugin invocation across the conversion.
tokio::task_local! {
    static EXPLICIT_NULL: std::cell::Cell<bool>;
}

impl AgentToolResult {
    pub(crate) async fn track_null<F: Future>(call: F) -> (F::Output, bool) {
        EXPLICIT_NULL
            .scope(std::cell::Cell::new(false), async {
                let result = call.await;
                (result, EXPLICIT_NULL.with(std::cell::Cell::get))
            })
            .await
    }
}

#[derive(Clone, Copy)]
pub(super) enum AgentCall {
    Open,
    Call,
    Detach,
}

impl PluginService {
    pub(crate) fn agent_tool_providers(&self) -> Vec<(String, u64)> {
        self.runtime.agent_instances(true)
    }

    /// Upstream `waitForRequiredPluginsReady`: launches never skip a required plugin.
    pub(crate) async fn required_plugins_ready(&self) -> Result<(), String> {
        self.runtime.required.ready().await
    }

    pub(crate) async fn open_agent_tools(
        &self,
        plugin_id: &str,
        instance: u64,
        request: &AgentOpenRequest,
    ) -> Result<AgentOpening, String> {
        let value = self
            .runtime
            .invoke_agent(plugin_id, instance, AgentCall::Open, json!(request))
            .await?;
        let opening: AgentOpening = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if let Some(program) = opening.launch.wrap.first()
            && !std::path::Path::new(program).is_absolute()
        {
            return Err("wrap executable must be an absolute path".into());
        }
        Ok(opening)
    }

    pub(crate) async fn call_agent_tool(
        &self,
        plugin_id: &str,
        instance: u64,
        agent: &PluginHookAgent,
        name: &str,
        input: Value,
    ) -> Result<AgentToolResult, String> {
        let payload = json!({"agent": agent, "name": name, "input": input});
        let value = self
            .runtime
            .invoke_agent(plugin_id, instance, AgentCall::Call, payload)
            .await?;
        let result: AgentToolResult = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if result.structured_content == Some(Value::Null) {
            let _ = EXPLICIT_NULL.try_with(|flag| flag.set(true));
        }
        Ok(result)
    }

    pub(crate) async fn detach_agent_tools(&self, agent_id: &str) {
        // A plugin may have unregistered its hook after attaching tools.
        let instances = self.runtime.agent_instances(false);
        futures_util::future::join_all(instances.iter().map(|(id, instance)| {
            self.runtime.invoke_agent(
                id,
                *instance,
                AgentCall::Detach,
                json!({"agentId":agent_id}),
            )
        }))
        .await;
    }
}
