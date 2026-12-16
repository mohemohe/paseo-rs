use super::{
    ToolContext, ToolDefinition, ToolOutput, ToolResult, ToolScope,
    agents::{check_labels, resolve, tool},
    parse_args,
};
use paseo_protocol::{
    AgentActiveTurnBehavior, AgentCreateRequest, ProviderOptions, SendAgentMessageRequestPayload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn definitions(top_level: bool) -> Vec<ToolDefinition> {
    let server = json!({"type":"string","minLength":1,"description":"Destination server ID from list_hosts; omit for this host."});
    let notify = |recipient: &str| {
        let description = if top_level {
            format!(
                "Agent-scoped only: get notified when the {recipient} agent finishes, errors, or needs permission."
            )
        } else {
            format!(
                "Get notified when the {recipient} agent finishes, errors, or needs permission. Set false for explicit reporting or no completion callback."
            )
        };
        json!({"type":"boolean","default":!top_level,"description":description})
    };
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
                "notifyOnFinish":notify("created")
            }),
            &["title", "provider", "initialPrompt"],
        ),
        tool(
            "send_agent_prompt",
            "Send agent prompt",
            if top_level {
                "Send a prompt to an agent. A running turn is interrupted unless activeTurnBehavior is steer."
            } else {
                "Send a message to another agent. The response returns at once. Its guidance says whether the message steers the running turn, waits for it to end, or interrupts it, and how to deliver a waiting message now. By default activeTurnBehavior is steer (or queue if the provider cannot steer); pass queue to wait for turn end. The recipient reads your messages in the order you sent them. A steer the recipient has not read is lost if its turn stops or is interrupted, along with the agent-queued messages it carried. Completion reports include the target’s last response by default. Paseo supplies caller identity."
            },
            json!({
                "serverId":server,
                "agentId":{"type":"string","description":"Full agent UUID or a unique ID prefix (for example, from list_agents or paseo ls)."},
                "prompt":{"type":"string"},
                "sessionMode":{"type":"string","description":"Optional mode to set before running the prompt."},
                "activeTurnBehavior":if top_level {
                    json!({"type":"string","enum":["interrupt","steer"],"description":r#"Default "interrupt": the running turn stops and a new turn starts with the prompt. "steer": the prompt joins the running turn; a provider that cannot steer interrupts the turn instead."#})
                } else {
                    json!({"type":"string","enum":["steer","queue","interrupt"],"description":r#"Default "steer": the message joins the running turn, or waits until the turn ends if the provider cannot steer. "queue": the message waits until the running turn ends. "interrupt": the running turn stops and a new turn starts with the message. A steer or interrupt carries earlier agent-queued messages ahead of it (never human-queued items), in order."#})
                },
                "notifyOnFinish":notify("prompted")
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
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "create_agent" => Some(create(ctx, scope, args).await),
        "send_agent_prompt" => Some(send(ctx, scope, args).await),
        _ => None,
    }
}

// The published schema uses workspaceId. Older external clients supply cwd
// or a detached relationship with a nested workspace instead.
fn top_level_placement(args: &mut Value) -> Result<String, String> {
    let path = match (args.get("relationship"), args.get("workspace")) {
        (None, None) if args.get("cwd").is_none() => {
            return Ok(paseo_core::paths::resolve_path_string("."));
        }
        (None, None) => args["cwd"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("cwd is required for legacy top-level create_agent calls")?
            .to_owned(),
        (Some(relationship), Some(workspace)) => {
            match relationship["kind"].as_str() {
                Some("subagent") => {
                    return Err(
                        "relationship subagent requires an agent-scoped tool session".into(),
                    );
                }
                Some("detached") => {}
                _ => return Err("Invalid create_agent relationship".into()),
            }
            match workspace["kind"].as_str() {
                Some("current") => {
                    return Err("workspace current requires an agent-scoped tool session".into());
                }
                Some("existing") => {
                    let id = workspace["workspaceId"]
                        .as_str()
                        .ok_or("workspaceId is required")?
                        .to_owned();
                    let cwd = match workspace.get("cwd") {
                        Some(value) => ToolScope::TopLevel.resolve_cwd(value.as_str())?,
                        None => paseo_core::paths::resolve_path_string("."),
                    };
                    args["workspaceId"] = json!(id);
                    cwd
                }
                Some("create") if workspace["source"]["kind"] == "directory" => {
                    ToolScope::TopLevel.resolve_cwd(workspace["source"]["path"].as_str())?
                }
                _ => {
                    return Err(
                        "Use create_workspace first, then create_agent with workspaceId.".into(),
                    );
                }
            }
        }
        _ => return Err("relationship and workspace must be provided together".into()),
    };
    for (key, setting) in [
        ("mode", "modeId"),
        ("thinking", "thinkingOptionId"),
        ("features", "features"),
    ] {
        if let Some(value) = args.get(key).cloned() {
            if !args["settings"].is_null() && !args["settings"].is_object() {
                return Err("Invalid create_agent settings".into());
            }
            args["settings"][setting] = value;
        }
    }
    Ok(paseo_core::paths::resolve_path_string(
        &paseo_core::workspace_provisioning::expand_tilde(path.trim()),
    ))
}

async fn create(ctx: &ToolContext, scope: &ToolScope, mut args: Value) -> ToolResult {
    let caller = scope.resolved_caller()?;
    let cwd = if let Some(caller) = caller {
        for key in ["relationship", "workspace"] {
            if args.get(key).is_some() {
                return Err(format!("Unsupported create_agent argument: {key}"));
            }
        }
        caller.cwd.clone()
    } else {
        top_level_placement(&mut args)?
    };
    let runtime_cwd = (args["workspace"]["kind"] == "existing"
        && args["workspace"].get("cwd").is_some())
    .then(|| cwd.clone());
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
    if caller.is_some() {
        check_labels(&args.labels)?;
        args.labels
            .insert("paseo.parent-server-id".into(), ctx.server_id().into());
    }
    let mut request: AgentCreateRequest = parse_args(json!({
        "requestId":uuid::Uuid::new_v4().to_string(),
        "initialPrompt":prompt, "labels":args.labels,
        "config":{"provider":provider,"model":model,"cwd":cwd,"title":title}
    }))?;
    request.fields.caller_agent_id = caller.map(|c| c.agent_id.clone());
    request.workspace_id = args.workspace_id;
    request.fields.background = args.background;
    let config = &mut request.fields.config;
    config.mode_id = args.settings.mode_id;
    config.thinking_option_id = args.settings.thinking_option_id;
    config.provider_options = args.settings.features;
    config.system_prompt = args.settings.system_prompt;
    let notify = caller.is_some() && args.notify_on_finish.unwrap_or(true);
    let agent = ctx
        .agent()?
        .create_for_tool(request, notify, runtime_cwd)
        .await?;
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

async fn send(ctx: &ToolContext, scope: &ToolScope, args: Value) -> ToolResult {
    let args: SendPrompt = parse_args(args)?;
    ctx.check_server_id(args.server_id.as_deref())?;
    let service = ctx.agent()?;
    let records = service.tool_records().await?;
    let target = resolve(&records, &args.agent_id)?;
    let caller = scope.resolved_caller()?;
    let title = if let Some(caller) = caller {
        if target.id == caller.agent_id {
            return Err(format!(
                "Agent {} cannot send a message to itself",
                target.id
            ));
        }
        resolve(&records, &caller.agent_id)?
            .title
            .as_option()
            .filter(|t| !t.is_empty())
            .cloned()
    } else {
        if args.active_turn_behavior == Some(AgentActiveTurnBehavior::Queue) {
            return Err(
                "Invalid tool arguments: activeTurnBehavior must be interrupt or steer".into(),
            );
        }
        None
    };
    let mut request: SendAgentMessageRequestPayload = parse_args(json!({
        "requestId":uuid::Uuid::new_v4().to_string(),"agentId":target.id,
        "text":args.prompt
    }))?;
    if let Some(caller) = caller {
        request.source_agent_id = Some(paseo_protocol::NonEmptyString::new(
            caller.agent_id.clone(),
        )?);
    }
    request.session_mode = args.session_mode;
    request.active_turn_behavior = args.active_turn_behavior;
    let notify = caller.is_some() && args.notify_on_finish.unwrap_or(true);
    let (receipt, status) = service.send_for_tool(request, title, notify).await?;
    if let Some(disposition) = receipt.disposition {
        return Ok(ToolOutput::structured(json!({
            "success":true,"disposition":disposition,"status":status,"guidance":receipt.guidance
        })));
    }
    let mut guidance = receipt.guidance;
    if notify {
        guidance.push_str(" You will get notified when the prompted agent finishes, errors, or needs permission. Do not poll for status; continue with other work until the notification arrives.");
    }
    let result = json!({"success":true,"deliveryStatus":"queued","messageId":receipt.message_id,"activeTurnBehavior":receipt.behavior,
        "status":status,"guidance":guidance});
    Ok(ToolOutput::structured(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_placement_has_no_current_workspace_or_parent() {
        assert_eq!(
            top_level_placement(&mut json!({})).unwrap(),
            paseo_core::paths::resolve_path_string(".")
        );
        let mut args = json!({"relationship":{"kind":"detached"},"workspace":{"kind":"current"}});
        assert_eq!(
            top_level_placement(&mut args).unwrap_err(),
            "workspace current requires an agent-scoped tool session"
        );
        args["relationship"]["kind"] = json!("subagent");
        assert_eq!(
            top_level_placement(&mut args).unwrap_err(),
            "relationship subagent requires an agent-scoped tool session"
        );
    }

    #[test]
    fn existing_workspace_accepts_explicit_runtime_directory() {
        let mut args = json!({
            "relationship":{"kind":"detached"},
            "workspace":{"kind":"existing","workspaceId":"w","cwd":" ./src "}
        });
        assert_eq!(
            top_level_placement(&mut args).unwrap(),
            paseo_core::paths::resolve_path_string("./src")
        );
        assert_eq!(args["workspaceId"], "w");
        args["workspace"]["cwd"] = json!("  ");
        assert_eq!(
            top_level_placement(&mut args).unwrap_err(),
            "cwd is required"
        );
    }

    #[test]
    fn top_level_prompts_are_direct_and_have_no_finish_subscription() {
        for tool in definitions(true) {
            let properties = &tool.input_schema["properties"];
            let notify = &properties["notifyOnFinish"];
            assert_eq!(notify["default"], false);
            assert!(
                notify["description"]
                    .as_str()
                    .unwrap()
                    .starts_with("Agent-scoped only:")
            );
            if tool.name == "send_agent_prompt" {
                assert_eq!(
                    properties["activeTurnBehavior"]["enum"],
                    json!(["interrupt", "steer"])
                );
                assert!(tool.description.contains("interrupted unless"));
            }
        }
    }
}
