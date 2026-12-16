use super::{
    ToolCaller, ToolContext, ToolDefinition, ToolOutput, ToolResult,
    agents::{check_labels, resolve, tool},
    parse_args,
};
use paseo_protocol::{
    AgentActiveTurnBehavior, AgentCreateRequest, ProviderOptions, SendAgentMessageRequestPayload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn definitions() -> Vec<ToolDefinition> {
    let server = json!({"type":"string","minLength":1,"description":"Destination server ID from list_hosts; omit for this host."});
    vec![
        tool(
            "create_agent",
            "Create agent",
            "Create an agent. Agent-scoped creation defaults to your workspace and creates your subagent. Top-level creation without workspaceId creates a new local workspace. Requires provider/model (for example codex/gpt-5.4) and an initial prompt. For a different provider, set settings.modeId from inspect_provider; omission is accepted for targets with no modes and for unattended execution supported by the target. Do not guess; call list_providers and list_models first if uncertain.",
            json!({
                "serverId":server,
                "title":{"type":"string","minLength":1,"maxLength":60,"description":"Short descriptive title (<= 60 chars) summarizing the agent's focus."},
                "provider":{"type":"string","description":"Required provider/model pair, for example codex/gpt-5.4."},
                "labels":{"type":"object","additionalProperties":{"type":"string"},"description":"Labels to set on the agent"},
                "settings":{"type":"object","additionalProperties":false,"description":"Initial runtime settings for the new agent.","properties":{
                    "modeId":{"type":"string","description":"Session mode to configure before the first run."},
                    "thinkingOptionId":{"type":"string","description":"Thinking option ID."},
                    "features":{"type":"object","additionalProperties":{},"description":"Provider-specific feature values, for example { fast_mode: true } for Codex."},
                    "systemPrompt":{"type":"string","description":"Optional system prompt applied to the new agent."}
                }},
                "initialPrompt":{"type":"string","minLength":1,"description":"Required first task to run immediately after creation."},
                "background":{"type":"boolean","description":"Hide the agent from the UI. Inherits your visibility when omitted. Omit unless the user asks for a specific value."},
                "workspaceId":{"type":"string","minLength":1,"description":"Existing workspace id. Agent-scoped calls default to the caller workspace; top-level calls create a new local workspace when omitted."},
                "notifyOnFinish":{"type":"boolean","default":true,"description":"Get notified when the created agent finishes, errors, or needs permission. Set false for explicit reporting or no completion callback."}
            }),
            &["title", "provider", "initialPrompt"],
        ),
        tool(
            "send_agent_prompt",
            "Send agent prompt",
            "Send a message to another agent. The response returns at once. Its guidance says whether the message steers the running turn, waits for it to end, or interrupts it, and how to deliver a waiting message now. By default activeTurnBehavior is steer (or queue if the provider cannot steer); pass queue to wait for turn end. The recipient reads your messages in the order you sent them. A steer the recipient has not read is lost if its turn stops or is interrupted, along with the agent-queued messages it carried. Completion reports include the target’s last response by default. Paseo supplies caller identity.",
            json!({
                "serverId":server,
                "agentId":{"type":"string","description":"Full agent UUID or a unique ID prefix (for example, from list_agents or paseo ls)."},
                "prompt":{"type":"string"},
                "sessionMode":{"type":"string","description":"Optional mode to set before running the prompt."},
                "activeTurnBehavior":{"type":"string","enum":["steer","queue","interrupt"],"description":r#"Default "steer": the message joins the running turn, or waits until the turn ends if the provider cannot steer. "queue": the message waits until the running turn ends. "interrupt": the running turn stops and a new turn starts with the message. A steer or interrupt carries earlier agent-queued messages ahead of it (never human-queued items), in order."#},
                "notifyOnFinish":{"type":"boolean","default":true,"description":"Get notified when the prompted agent finishes, errors, or needs permission. Set false for explicit reporting or no completion callback."}
            }),
            &["agentId", "prompt"],
        ),
    ]
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    mode_id: Option<String>,
    thinking_option_id: Option<String>,
    features: Option<ProviderOptions>,
    system_prompt: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Create {
    server_id: Option<String>,
    title: String,
    provider: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    settings: Settings,
    initial_prompt: String,
    background: Option<bool>,
    workspace_id: Option<String>,
    notify_on_finish: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SendPrompt {
    server_id: Option<String>,
    agent_id: String,
    prompt: String,
    session_mode: Option<String>,
    active_turn_behavior: Option<AgentActiveTurnBehavior>,
    notify_on_finish: Option<bool>,
}

pub(super) async fn call(
    ctx: &ToolContext,
    caller: &ToolCaller,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "create_agent" => Some(create(ctx, caller, args).await),
        "send_agent_prompt" => Some(send(ctx, caller, args).await),
        _ => None,
    }
}

async fn create(ctx: &ToolContext, caller: &ToolCaller, args: Value) -> ToolResult {
    for key in ["relationship", "workspace"] {
        if args.get(key).is_some() {
            return Err(format!("Unsupported create_agent argument: {key}"));
        }
    }
    let mut args: Create = parse_args(args)?;
    ctx.check_server_id(args.server_id.as_deref())?;
    let (provider, model) = args
        .provider
        .split_once('/')
        .map(|(p, m)| (p.trim(), m.trim()))
        .filter(|(p, m)| !p.is_empty() && !m.is_empty())
        .ok_or("provider must be provider/model, for example claude/sonnet")?;
    if provider != "claude" {
        return Err(format!(
            "Unsupported provider '{provider}': this daemon supports only claude"
        ));
    }
    let title = args.title.trim();
    if !(1..=60).contains(&title.encode_utf16().count()) {
        return Err("Title is required and must be 60 characters or fewer".into());
    }
    let prompt = args.initial_prompt.trim();
    if prompt.is_empty() {
        return Err("initialPrompt is required".into());
    }
    if args.workspace_id.as_deref() == Some("") {
        return Err("workspaceId cannot be empty".into());
    }
    check_labels(&args.labels)?;
    args.labels
        .insert("paseo.parent-server-id".into(), ctx.server_id().into());
    let mut request: AgentCreateRequest = parse_args(json!({
        "requestId":uuid::Uuid::new_v4().to_string(),
        "callerAgentId":caller.agent_id, "initialPrompt":prompt, "labels":args.labels,
        "config":{"provider":provider,"model":model,"cwd":caller.cwd,"title":title}
    }))?;
    request.workspace_id = args.workspace_id;
    request.fields.background = args.background;
    let config = &mut request.fields.config;
    config.mode_id = args.settings.mode_id;
    config.thinking_option_id = args.settings.thinking_option_id;
    config.provider_options = args.settings.features;
    config.system_prompt = args.settings.system_prompt;
    let notify = args.notify_on_finish.unwrap_or(true);
    let agent = ctx.agent()?.create_for_tool(request, notify).await?;
    let guidance = if notify {
        "You will get notified when the created agent finishes, errors, or needs permission. Do not poll for status; continue with other work until the notification arrives."
    } else {
        "Creation acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs."
    };
    let mut result = json!({"agentId":agent.id,"type":agent.provider,"status":agent.status,"cwd":agent.cwd,
        "currentModeId":agent.current_mode_id,"availableModes":agent.available_modes,"guidance":guidance});
    if let Some(id) = agent.workspace_id {
        result["workspaceId"] = json!(id);
    }
    Ok(ToolOutput::structured(result))
}

async fn send(ctx: &ToolContext, caller: &ToolCaller, args: Value) -> ToolResult {
    let args: SendPrompt = parse_args(args)?;
    ctx.check_server_id(args.server_id.as_deref())?;
    let service = ctx.agent()?;
    let records = service.tool_records().await?;
    let target = resolve(&records, &args.agent_id)?;
    if target.id == caller.agent_id {
        return Err(format!(
            "Agent {} cannot send a message to itself",
            target.id
        ));
    }
    let title = resolve(&records, &caller.agent_id)?
        .title
        .as_option()
        .filter(|t| !t.is_empty())
        .cloned();
    let mut request: SendAgentMessageRequestPayload = parse_args(json!({
        "requestId":uuid::Uuid::new_v4().to_string(),"agentId":target.id,
        "sourceAgentId":caller.agent_id,"text":args.prompt
    }))?;
    request.session_mode = args.session_mode;
    request.active_turn_behavior = args.active_turn_behavior;
    let notify = args.notify_on_finish.unwrap_or(true);
    let (receipt, status) = service.send_for_tool(request, title, notify).await?;
    let mut guidance = receipt.guidance;
    if notify {
        guidance.push_str(" You will get notified when the prompted agent finishes, errors, or needs permission. Do not poll for status; continue with other work until the notification arrives.");
    }
    let result = json!({"success":true,"deliveryStatus":"queued","messageId":receipt.message_id,"activeTurnBehavior":receipt.behavior,
        "status":status,"guidance":guidance});
    Ok(ToolOutput::structured(result))
}
