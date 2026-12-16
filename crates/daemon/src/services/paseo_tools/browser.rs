use super::{ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope};
use crate::services::browser_tools::{self, BrowserToolCaller};

pub(super) fn definitions() -> Vec<ToolDefinition> {
    browser_tools::definitions()
        .into_iter()
        .map(|tool| ToolDefinition {
            name: tool.name,
            title: None,
            description: tool.description,
            group: ToolGroup::Browser,
            agent_only: true,
            input_schema: tool.input_schema,
        })
        .collect()
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: serde_json::Value,
) -> Option<ToolResult> {
    if !definitions().iter().any(|tool| tool.name == name) {
        return None;
    }
    let caller = match scope.require(name) {
        Ok(caller) => caller,
        Err(error) => return Some(Err(error)),
    };
    let caller = BrowserToolCaller {
        agent_id: caller.agent_id.clone(),
        cwd: Some(caller.cwd.clone()),
        workspace_id: caller.workspace_id.clone(),
    };
    let output = browser_tools::call(ctx.browser(), &caller, name, args).await;
    Some(Ok(ToolOutput {
        content: output.content,
        structured_content: output.structured_content,
        is_error: output.is_error,
    }))
}
