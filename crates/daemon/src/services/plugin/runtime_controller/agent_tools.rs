use super::super::agent_tools::AgentCall;
use super::{PLUGIN_RPC_TIMEOUT, PluginRuntimeController, PluginRuntimeState, Worker};
use paseo_plugin_runtime::PluginError;
use serde_json::Value;
use std::time::Duration;

const TOOL_TIMEOUT: Duration = Duration::from_secs(600);

impl Worker {
    fn agent_instance(&self, require_hook: bool) -> Option<u64> {
        match self {
            Self::Process(process) => process.agent_instance(require_hook),
            Self::Thread(runtime, instance) => (!require_hook
                || runtime
                    .lifecycle_capabilities()
                    .hooks
                    .iter()
                    .any(|hook| hook == "agent.open.before"))
            .then_some(*instance),
        }
    }
}

impl PluginRuntimeController {
    #[cfg(test)]
    pub(in crate::services::plugin) fn in_process() -> Self {
        Self {
            host: super::Host::InProcess,
            ..Default::default()
        }
    }

    pub(in crate::services::plugin) fn agent_instances(
        &self,
        require_hook: bool,
    ) -> Vec<(String, u64)> {
        let mut instances: Vec<_> = self
            .states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(id, state)| {
                let PluginRuntimeState::Running(plugin) = state else {
                    return None;
                };
                Some((
                    id.clone(),
                    plugin.runtime.as_ref()?.agent_instance(require_hook)?,
                ))
            })
            .collect();
        instances.sort_unstable();
        instances
    }

    pub(in crate::services::plugin) async fn invoke_agent(
        &self,
        id: &str,
        instance: u64,
        call: AgentCall,
        payload: Value,
    ) -> Result<Value, String> {
        let unavailable = || format!("Plugin is not available: {id}");
        let worker = self
            .worker(id, "agent", "tools")
            .map_err(|_| unavailable())?;
        let timeout = match call {
            AgentCall::Call => TOOL_TIMEOUT,
            AgentCall::Open | AgentCall::Detach => PLUGIN_RPC_TIMEOUT,
        };
        let reply = match worker {
            Worker::Process(process) => {
                process
                    .invoke_agent(id, instance, call, payload, timeout)
                    .await?
            }
            Worker::Thread(runtime, current) => {
                if current != instance {
                    return Err(unavailable());
                }
                crate::services::plugin::caller::spawn_blocking(move || match call {
                    AgentCall::Open => runtime.open_agent_tools(payload, timeout),
                    AgentCall::Call => runtime.call_agent_tool(payload, timeout),
                    AgentCall::Detach => runtime.detach_agent_tools(payload, timeout),
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| match e {
                    PluginError::RpcHandler { message, .. } => message,
                    PluginError::WorkerExited { .. } => unavailable(),
                    _ => e.to_string(),
                })?
            }
        };
        Ok(reply.unwrap_or(Value::Null))
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn expired_tool_call_keeps_the_same_child() {
    use crate::services::plugin::supervisor::test_host;
    use serde_json::json;

    let Some(host) = test_host("expired_tool_call_keeps_the_same_child") else {
        return;
    };
    let source = tempfile::tempdir().unwrap();
    let id = "slow-tool";
    std::fs::write(
        source.path().join("paseo-plugin.json"),
        r#"{"id":"slow-tool","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        source.path().join("index.server.ts"),
        r#"
        import { defineAgentTool } from "@getpaseo/plugin/server";
        import { z } from "zod";
        export default server => {
            const tool = defineAgentTool({
                name: "slow", description: "Wait", input: z.boolean(),
                execute: wait => wait ? new Promise(() => {}) : {text:"ok"}
            });
            server.addHook("agent.open.before", ({request}) => ({...request, tools:[tool]}));
            return () => {};
        };
    "#,
    )
    .unwrap();
    let controller = PluginRuntimeController::with_test_host(host);
    controller.start(id, source.path()).await.unwrap();
    let instance = controller.agent_instances(true)[0].1;
    controller
        .invoke_agent(
            id,
            instance,
            AgentCall::Open,
            json!({"agentId":"a","purpose":"interactive"}),
        )
        .await
        .unwrap();
    let Worker::Process(process) = controller.worker(id, "agent", "tools").unwrap() else {
        panic!("expected child")
    };
    let payload = |wait| json!({"agent":{"id":"a"},"name":"slow","input":wait});
    let error = process
        .invoke_agent(
            id,
            instance,
            AgentCall::Call,
            payload(true),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    let result = controller
        .invoke_agent(id, instance, AgentCall::Call, payload(false))
        .await
        .unwrap();
    assert_eq!(result, json!({"text":"ok"}));
    controller.stop(id).await.unwrap();
}
