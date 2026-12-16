use super::{
    SHUTDOWN, ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope, parse_args,
};
use serde_json::{Value, json};

pub(super) fn definitions() -> [ToolDefinition; 2] {
    let tool = |name, title, description| ToolDefinition {
        name,
        title: Some(title),
        description,
        group: ToolGroup::ChangeRequests,
        agent_only: true,
        input_schema: json!({
            "type":"object",
            "properties":{"url":{"type":"string","minLength":1,"description":"URL of a pull request or merge request on a supported forge."}},
            "required":["url"]
        }),
    };
    [
        tool(
            "subscribe_change_request",
            "Watch change request",
            "Watch a pull request or merge request for check failures, passing checks, new comments, reviews, approvals, and closure. Returns the current state and sends future updates after your current turn.",
        ),
        tool(
            "unsubscribe_change_request",
            "Stop watching change request",
            "Stop your watch and discard its unsent updates.",
        ),
    ]
}

#[derive(serde::Deserialize)]
struct Args {
    url: String,
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> ToolResult {
    let agent_id = &scope.require(name)?.agent_id;
    let args = parse_args::<Args>(args)?;
    let url = args.url.trim();
    if url.is_empty() {
        return Err("Invalid tool arguments: url must not be empty".into());
    }
    let watches = ctx.workspace.change_requests.upgrade().ok_or(SHUTDOWN)?;
    let value = match name {
        "subscribe_change_request" => {
            let storage = ctx.workspace()?.update_publisher().agent_storage();
            watches
                .subscribe(agent_id, url, move |id| {
                    matches!(storage.get(id), Ok(Some(record)) if record.archived_at.as_option().is_none())
                })
                .await?
        }
        _ => watches.unsubscribe(agent_id, url).await?,
    };
    Ok(ToolOutput::structured(value))
}
