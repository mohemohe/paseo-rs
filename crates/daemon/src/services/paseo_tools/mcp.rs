//! JSON-RPC handling shared by Paseo MCP transports.
use super::{ToolContext, ToolScope, plugin_tools};
use crate::services::plugin::caller;
use serde_json::{Value, json};

pub(crate) struct McpServerInfo {
    pub name: &'static str,
    pub version: &'static str,
}

pub(crate) const MODERN_VERSION: &str = "2026-07-28";
pub(crate) const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const HTTP_SERVER_INFO: McpServerInfo = McpServerInfo {
    name: "agent-mcp",
    version: "2.0.0",
};

// The 2026-07-28 per-request protocol skips initialize.
fn protocol_version(requested: &Value) -> &str {
    match requested.as_str() {
        Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => version,
        _ => "2025-11-25",
    }
}

/// Notifications and responses have no reply.
pub(crate) async fn handle_mcp_message(
    ctx: &ToolContext,
    scope: &ToolScope,
    info: &McpServerInfo,
    message: Value,
) -> Option<Value> {
    let raw_id = message.get("id");
    if raw_id.is_some() && (message.get("result").is_some() || message.get("error").is_some()) {
        return None;
    }
    let id = raw_id.filter(|id| id.is_string() || id.is_number());
    let Some(method) = message["method"]
        .as_str()
        .filter(|_| message["jsonrpc"] == "2.0" && (raw_id.is_none() || id.is_some()))
    else {
        return Some(json!({
            "jsonrpc":"2.0","id":id,"error":{"code":-32600,"message":"Invalid Request"}
        }));
    };
    let id = id?;
    let params = &message["params"];
    let failed = |message: String| {
        Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":message}}))
    };
    let mut result = match method {
        "server/discover" => json!({
            "supportedVersions":[MODERN_VERSION],
            "capabilities":{"tools":{"listChanged":true}}
        }),
        "initialize" => json!({
            "protocolVersion": protocol_version(&params["protocolVersion"]),
            "capabilities": {"tools": {}},
            "serverInfo": {"name":info.name,"version":info.version}
        }),
        "notifications/initialized" => return None,
        "ping" => json!({}),
        "tools/list" => {
            let (builtins, plugins) = match plugin_tools::catalog(ctx, scope).await {
                Ok(catalog) => catalog,
                Err(message) => return failed(message),
            };
            let tools = builtins
                .iter()
                .map(|t| json!(t))
                .chain(plugins.iter().map(|t| json!(t.definition)))
                .collect();
            json!({"tools":Value::Array(tools)})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let (tools, plugins) = match plugin_tools::catalog(ctx, scope).await {
                Ok(catalog) => catalog,
                Err(message) => return failed(message),
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let run = async {
                let mut explicit_null = false;
                let output = if tools.iter().any(|tool| tool.name == name) {
                    super::call(ctx, scope, name, args).await
                } else if let ToolScope::Agent(caller) = scope
                    && let Some(tool) = plugins.iter().find(|t| t.definition.name == name)
                {
                    let (result, null) = crate::services::plugin::AgentToolResult::track_null(
                        tool.call(ctx, &caller.agent_id, args),
                    )
                    .await;
                    explicit_null = null;
                    Some(result)
                } else {
                    None
                };
                (output, explicit_null)
            };
            // Plugins learn that the agent acts, for whoever caused its turn.
            let (output, explicit_null) = match (scope, ctx.agent()) {
                (ToolScope::Agent(agent), Ok(agents)) => {
                    let caller = agents.tool_caller(&agent.agent_id).await;
                    Box::pin(caller::scope(caller, run)).await
                }
                _ => Box::pin(run).await,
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
                    let mut result = json!({"content":output.content,"isError":output.is_error});
                    if explicit_null || !output.structured_content.is_null() {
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
    if params["_meta"][VERSION_KEY] == MODERN_VERSION || method == "server/discover" {
        result["_meta"]["io.modelcontextprotocol/serverInfo"] =
            json!({"name":info.name,"version":info.version});
    }
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

#[cfg(test)]
pub(crate) fn test_context() -> ToolContext {
    use crate::services::{LaunchState, daemon_config::DaemonConfigStore, password::PasswordStore};
    use std::sync::Arc;

    // Only the startup config snapshot is used. No running services are needed.
    let home = tempfile::tempdir().unwrap();
    let launch = LaunchState {
        main_tcp: None,
        main_dual_stack: crate::services::network_tunnel::listeners::ipv6_wildcard_is_dual_stack(),
        password: Arc::new(PasswordStore::load(home.path(), None).unwrap()),
        local_credential: String::new(),
        options: Default::default(),
        started_at: String::new(),
        server_info: Arc::new(
            serde_json::from_value(json!({"status":"server_info","serverId":"test"})).unwrap(),
        ),
    };
    ToolContext {
        plugin_tools: Default::default(),
        workspace: Default::default(),
        schedule: Default::default(),
        config: DaemonConfigStore::new(
            home.path().to_owned(),
            Default::default(),
            Default::default(),
            &launch,
        ),
        browser: Default::default(),
        hosts: crate::services::connected_hosts::ConnectedHostsService::new(
            home.path(),
            &launch.server_info,
            None,
            "ssh".into(),
        ),
        info: launch.server_info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_negotiates_version_and_uses_transport_identity() {
        let ctx = test_context();
        for (requested, expected) in [("2025-03-26", "2025-03-26"), ("unknown", "2025-11-25")] {
            let reply = handle_mcp_message(
                &ctx, &ToolScope::TopLevel, &HTTP_SERVER_INFO,
                json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":requested}}),
            ).await.unwrap();
            assert_eq!(
                reply,
                json!({
                    "jsonrpc":"2.0","id":"init","result":{
                        "protocolVersion":expected,
                        "capabilities":{"tools":{}},
                        "serverInfo":{"name":"agent-mcp","version":"2.0.0"}
                    }
                })
            );
        }
    }

    #[tokio::test]
    async fn only_requests_get_replies_and_calls_respect_the_catalog() {
        let ctx = test_context();
        let scope = ToolScope::TopLevel;
        let handle = |message| handle_mcp_message(&ctx, &scope, &HTTP_SERVER_INFO, message);
        for message in [
            json!({"jsonrpc":"2.0","id":3,"result":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","method":"ping"}),
        ] {
            assert!(handle(message).await.is_none());
        }
        let ping = handle(json!({"jsonrpc":"2.0","id":0,"method":"ping"}))
            .await
            .unwrap();
        assert_eq!(ping, json!({"jsonrpc":"2.0","id":0,"result":{}}));
        let unknown = handle(json!({"jsonrpc":"2.0","id":1,"method":"unknown"}))
            .await
            .unwrap();
        assert_eq!(unknown["error"]["code"], -32601);

        let list = handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "list_agents"));
        assert!(!tools.iter().any(|tool| tool["name"] == "create_heartbeat"));
        let excluded = handle(json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"create_heartbeat"}
        }))
        .await
        .unwrap();
        assert_eq!(
            excluded["error"],
            json!({"code":-32602,"message":"Tool create_heartbeat not found"})
        );
    }
}
