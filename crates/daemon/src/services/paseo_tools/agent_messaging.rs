use super::{
    ToolContext, ToolDefinition, ToolOutput, ToolResult, ToolScope,
    agents::{check_labels, resolve, tool},
    hosts::{self, Failure},
    parse_args,
};
use crate::services::connected_hosts::HostClient;
use paseo_core::agent_subscriptions::AgentSubscription;
use paseo_protocol::{
    AgentActiveTurnBehavior, AgentCreateRequest, AgentSnapshot, DaemonPermission, ProviderOptions,
    SendAgentMessageRequestPayload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

pub(super) fn definitions(top_level: bool) -> Vec<ToolDefinition> {
    let server = json!({"type":"string","minLength":1,"description":"Destination server ID from list_hosts; omit for this host."});
    let id = json!({"type":"string","description":"Full agent UUID or a unique ID prefix (for example, from list_agents or paseo ls)."});
    let detached = json!({
        "type":"boolean","default":false,
        "description":if top_level {
            "Agent-scoped only: create an independent agent with no parent link."
        } else {
            "Create an independent agent with no parent link, UI nesting, or archive cascade. Defaults to false (attached subagent). Setting true flips the default for subscribe to false."
        }
    });
    let subscribe = json!({"type":"boolean","description":if top_level {
        "Agent-scoped only: create a durable subscription for lifecycle updates from the created agent."
    } else {
        "Create a durable subscription to receive updates when this agent settles (idle with no active work or PR watches), errors, needs input, or closes while active. Defaults to true for attached subagents and false when detached."
    }});
    let agent_only = |tool| ToolDefinition {
        agent_only: true,
        ..tool
    };
    vec![
        tool(
            "create_agent",
            "Create agent",
            "Create an agent. Agent-scoped creation defaults to your workspace, attaches it as your subagent, and creates a durable subscription so you hear when it settles (idle with no active work or PR watches), errors, needs input, or closes while active. Pass detached=true to create an independent agent with no parent link or archive cascade (defaults subscribe to false). Top-level creation without workspaceId creates a new local workspace. Requires provider/model (for example codex/gpt-5.4) and an initial prompt. For a different provider, set settings.modeId from inspect_provider; omission is accepted for targets with no modes and for unattended execution supported by the target. Do not guess; call list_providers and list_models first if uncertain.",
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
                "detached":detached,
                "subscribe":subscribe
            }),
            &["title", "provider", "initialPrompt"],
        ),
        tool(
            "send_agent_prompt",
            "Send agent prompt",
            if top_level {
                "Send a prompt to an agent. With activeTurnBehavior queue, ordinary prompts wait for a running turn to end. Some provider commands can run alongside an active turn. The default is interrupt."
            } else {
                "Send a message to another agent. The response returns at once without changing your subscriptions and reports `subscribed: true | false`. Its guidance says whether the message steers the running turn, waits for it to end, or interrupts it, how to deliver a waiting message now, and whether you will be notified automatically (call subscribe_agent if you are not subscribed and want lifecycle updates). By default activeTurnBehavior is steer (or queue if the provider cannot steer); pass queue to wait for turn end. The recipient reads your messages in the order you sent them. A steer the recipient has not read is lost if its turn stops or is interrupted, along with the agent-queued messages it carried. Updates include the target’s last response. Paseo supplies caller identity."
            },
            json!({
                "serverId":server,
                "agentId":id,
                "prompt":{"type":"string"},
                "sessionMode":{"type":"string","description":"Optional mode to set before running the prompt."},
                "activeTurnBehavior":if top_level {
                    json!({"type":"string","enum":["steer","queue","interrupt"],"description":r#"Default "interrupt": the running turn stops and a new turn starts with the prompt. "steer": the prompt joins the running turn; a provider that cannot steer interrupts the turn instead. "queue": ordinary prompts wait for the running turn to end. Some provider commands can run alongside an active turn."#})
                } else {
                    json!({"type":"string","enum":["steer","queue","interrupt"],"description":r#"Default "steer": the message joins the running turn, or waits until the turn ends if the provider cannot steer. "queue": the message waits until the running turn ends. "interrupt": the running turn stops and a new turn starts with the message. A steer or interrupt carries earlier agent-queued messages ahead of it (never human-queued items), in order."#})
                }
            }),
            &["agentId", "prompt"],
        ),
        agent_only(tool(
            "subscribe_agent",
            "Subscribe to agent",
            "Create or keep a durable subscription to another agent so you are notified whenever it settles (idle with no active work or PR watches), errors, needs input, or closes while active. Idempotent. Supports local and remote hosts via serverId.",
            json!({"agentId":id,"serverId":server}),
            &["agentId"],
        )),
        agent_only(tool(
            "unsubscribe_agent",
            "Unsubscribe from agent",
            "Remove your durable subscription to another agent. Idempotent; succeeds even if already unsubscribed or if the target host is offline.",
            json!({"agentId":id,"serverId":server}),
            &["agentId"],
        )),
        agent_only(tool(
            "list_agent_subscriptions",
            "List agent subscriptions",
            "List all active durable agent subscriptions owned by this agent.",
            json!({}),
            &[],
        )),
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
    title: String,
    provider: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    settings: Settings,
    initial_prompt: String,
    background: Option<bool>,
    workspace_id: Option<String>,
    #[serde(default)]
    detached: bool,
    subscribe: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SendPrompt {
    #[serde(rename = "serverId")]
    _server_id: Option<String>,
    agent_id: String,
    prompt: String,
    session_mode: Option<String>,
    active_turn_behavior: Option<AgentActiveTurnBehavior>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    #[serde(rename = "serverId")]
    _server_id: Option<String>,
    agent_id: String,
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "create_agent" => Some(Box::pin(create(ctx, scope, args)).await),
        "send_agent_prompt" => Some(send(ctx, scope, args).await),
        "subscribe_agent" => Some(subscribe(ctx, scope, args).await),
        "unsubscribe_agent" => Some(unsubscribe(ctx, scope, args).await),
        "list_agent_subscriptions" => Some(list_subscriptions(ctx, scope).await),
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
    if args.workspace_id.as_deref() == Some("") {
        return Err("workspaceId cannot be empty".into());
    }
    if caller.is_some() {
        check_labels(&args.labels)?;
        if !args.detached {
            args.labels
                .insert("paseo.parent-server-id".into(), ctx.server_id().into());
        }
    }
    let (provider, model) = args.provider()?;
    let (title, prompt) = args.texts()?;
    let mut request: AgentCreateRequest = parse_args(json!({
        "requestId":uuid::Uuid::new_v4().to_string(),
        "initialPrompt":prompt, "labels":args.labels,
        "config":{"provider":provider,"model":model,"cwd":cwd,"title":title}
    }))?;
    request.fields.caller_agent_id = caller.map(|c| c.agent_id.clone());
    request.workspace_id = args.workspace_id;
    request.fields.background = args.background;
    request.fields.detached = args.detached;
    let config = &mut request.fields.config;
    config.mode_id = args.settings.mode_id;
    config.thinking_option_id = args.settings.thinking_option_id;
    config.provider_options = args.settings.features;
    config.system_prompt = args.settings.system_prompt;
    let subscribed = caller.is_some() && args.subscribe.unwrap_or(!args.detached);
    let agent = ctx
        .agent()?
        .create_for_tool(request, subscribed, runtime_cwd)
        .await?;
    let guidance = create_guidance(ctx, scope, subscribed).await?;
    let mut result = json!({"agentId":agent.id,"type":agent.provider,"status":agent.status,"cwd":agent.cwd,
        "currentModeId":agent.current_mode_id,"availableModes":agent.available_modes,"detached":args.detached,"subscribed":subscribed,"guidance":guidance});
    if let Some(id) = agent.workspace_id {
        result["workspaceId"] = json!(id);
    }
    Ok(ToolOutput::structured(result))
}

async fn create_guidance(
    ctx: &ToolContext,
    scope: &ToolScope,
    subscribed: bool,
) -> Result<String, String> {
    Ok(match scope.resolved_caller()? {
        Some(caller) if subscribed => format!(
            "You have a durable subscription to this agent and will be notified when it settles (idle with no active work or PR watches), errors, needs input, or closes while active. {} Call unsubscribe_agent to stop receiving updates.",
            ctx.agent()?.update_guidance(&caller.agent_id).await
        ),
        Some(_) => "Creation acknowledged. You are not subscribed to this agent; call subscribe_agent if you want lifecycle updates, or check with get_agent_status/get_agent_activity.".to_owned(),
        None => "Creation acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs.".to_owned(),
    })
}

/// Whether the caller hears of the agent it wrote to.
async fn send_guidance(
    ctx: &ToolContext,
    scope: &ToolScope,
    subscribed: bool,
) -> Result<String, String> {
    Ok(match scope.resolved_caller()?.filter(|_| subscribed) {
        Some(caller) => format!(
            "You are subscribed to this agent and will be notified when it settles, errors, needs input, or closes while active. {}",
            ctx.agent()?.update_guidance(&caller.agent_id).await
        ),
        None => "You are not subscribed to this agent and will not be notified automatically. Call subscribe_agent if you want lifecycle updates.".to_owned(),
    })
}

impl Create {
    fn provider(&self) -> Result<(&str, &str), String> {
        self.provider
            .split_once('/')
            .map(|(p, m)| (p.trim(), m.trim()))
            .filter(|(p, m)| !p.is_empty() && !m.is_empty())
            .ok_or_else(|| "provider must be provider/model, for example claude/sonnet".into())
    }

    fn texts(&self) -> Result<(&str, &str), String> {
        let title = self.title.trim();
        if !(1..=60).contains(&title.encode_utf16().count()) {
            return Err("Title is required and must be 60 characters or fewer".into());
        }
        let prompt = self.initial_prompt.trim();
        if prompt.is_empty() {
            return Err("initialPrompt is required".into());
        }
        Ok((title, prompt))
    }
}

/// The calling agent, which another host cannot see.
pub(super) async fn caller_snapshot(
    ctx: &ToolContext,
    scope: &ToolScope,
) -> Result<Option<AgentSnapshot>, String> {
    let Some(caller) = scope.resolved_caller()? else {
        return Ok(None);
    };
    let service = ctx.agent()?;
    let records = service.tool_records().await?;
    let caller = resolve(&records, &caller.agent_id)?;
    Ok(Some(service.tool_snapshot(caller).await))
}

pub(super) async fn create_remote(
    ctx: &ToolContext,
    scope: &ToolScope,
    server: &str,
    host: &mut HostClient,
    args: Value,
) -> Result<Value, Failure> {
    for key in ["relationship", "workspace", "cwd"] {
        if args.get(key).is_some() {
            return Err(format!("Unsupported create_agent argument: {key}").into());
        }
    }
    let mut args: Create = parse_args(args)?;
    let caller = caller_snapshot(ctx, scope).await?;
    if caller.is_some() {
        check_labels(&args.labels)?;
    }
    if let Some(caller) = caller.as_ref().filter(|_| !args.detached) {
        let labels = [
            ("paseo.parent-agent-id", caller.id.as_str()),
            ("paseo.parent-server-id", ctx.server_id()),
        ];
        args.labels
            .extend(labels.map(|(name, value)| (name.to_owned(), value.to_owned())));
    }
    let (provider, model) = args.provider()?;
    let (title, prompt) = args.texts()?;
    let workspace = args.workspace_id.as_deref();
    let workspace = workspace
        .filter(|id| !id.is_empty())
        .ok_or("workspaceId is required when targeting a remote host")?;
    hosts::needs(host, "creationLifecycle", "create agents on it")?;
    let row = hosts::find_workspace(host, workspace).await?;
    let row = row.ok_or_else(|| format!("Workspace {workspace} not found"))?;
    let mut config = json!({
        "provider":provider,"model":model,"cwd":row.workspace_directory,"title":title
    });
    // An agent of the caller's provider starts in the caller's mode, as it would on this host.
    let mode = args.settings.mode_id.clone().or_else(|| {
        let caller = caller.as_ref().filter(|c| c.provider == provider)?;
        caller.current_mode_id.as_option().cloned()
    });
    if let Some(mode) = mode {
        config["modeId"] = json!(mode);
    }
    if let Some(thinking) = &args.settings.thinking_option_id {
        config["thinkingOptionId"] = json!(thinking);
    }
    if let Some(features) = &args.settings.features {
        config["featureValues"] = json!(features);
    }
    if let Some(prompt) = &args.settings.system_prompt {
        config["systemPrompt"] = json!(prompt);
    }
    let mut request = json!({
        "type":"agent.create.request","idempotencyKey":uuid::Uuid::new_v4().to_string(),
        "config":config,"workspaceId":workspace,"labels":args.labels,"initialPrompt":prompt,
    });
    let hidden = caller.as_ref().is_some_and(|c| c.background == Some(true));
    if args.background.unwrap_or(hidden) {
        hosts::needs(host, "backgroundWorkspaces", "create background agents")?;
        request["background"] = json!(true);
    }
    let mut answer = host.request_unbounded(request).await?;
    hosts::refused(&answer)?;
    let agent = answer["agent"].take();
    if agent.is_null() {
        return Err("Agent creation failed".into());
    }
    let subscribed = caller.is_some() && args.subscribe.unwrap_or(!args.detached);
    if let Some(caller) = caller.filter(|_| subscribed) {
        ctx.agent()?
            .subscribe_remote_agent(&caller.id, server, &agent, Some(!args.detached))
            .await?;
    }
    let mut result = json!({
        "agentId":agent["id"],"type":agent["provider"],"status":agent["status"],"cwd":agent["cwd"],
        "currentModeId":agent["currentModeId"],"availableModes":agent["availableModes"],
        "detached":args.detached,"subscribed":subscribed,
        "guidance":create_guidance(ctx, scope, subscribed).await?,
    });
    if agent["workspaceId"].is_string() {
        result["workspaceId"] = agent["workspaceId"].clone();
    }
    Ok(result)
}

/// What a sender that is no agent hears of a prompt that waits.
const QUEUED_PROMPT: &str = "Accepted into the queue. Ordinary prompts wait for an active turn to end. Some provider commands can run alongside an active turn. A separate steer or interrupt sends its own prompt and leaves this prompt queued.";

pub(super) async fn send_remote(
    ctx: &ToolContext,
    scope: &ToolScope,
    server: &str,
    host: &mut HostClient,
    args: Value,
) -> Result<Value, Failure> {
    /// The host may have to start the agent's provider first.
    const TIMEOUT: Duration = Duration::from_secs(150);

    let agent = hosts::target(host, &args).await?;
    let args: SendPrompt = parse_args(args)?;
    let id = agent["id"].as_str().unwrap_or_default();
    let mut request = json!({
        "type":"send_agent_message_request","agentId":id,"text":args.prompt,
        "messageId":uuid::Uuid::new_v4().to_string(),
    });
    let caller = scope.resolved_caller()?;
    let mut behavior = args.active_turn_behavior;
    if let Some(caller) = caller {
        request["sourceAgentId"] = json!(caller.agent_id);
        request["sourceAgentServerId"] = json!(ctx.server_id());
        if let Some(mode) = &args.session_mode {
            request["sessionMode"] = json!(mode);
        }
        if !host.supports("agentActiveTurnBehaviors") {
            // Such a host queues every message of an agent.
            if behavior == Some(AgentActiveTurnBehavior::Steer) {
                hosts::needs(host, "agentActiveTurnBehaviors", "steer a running turn")?;
            }
            behavior = behavior.filter(|b| *b != AgentActiveTurnBehavior::Queue);
        }
    } else {
        if behavior == Some(AgentActiveTurnBehavior::Queue) {
            hosts::needs(
                host,
                "nonAgentMessageQueue",
                "queue a message behind a running turn without an agent sender",
            )?;
        }
        if let Some(mode) = &args.session_mode {
            let answer = host
                .request(json!({"type":"set_agent_mode_request","agentId":id,"modeId":mode}))
                .await?;
            hosts::accepted(&answer, "The host did not set the mode")?;
        }
    }
    if let Some(behavior) = behavior {
        request["activeTurnBehavior"] = json!(behavior);
    }
    let receipt = host.request_within(request, TIMEOUT).await?;
    hosts::accepted(&receipt, "The host did not accept the message")?;
    let subscribed = match caller {
        Some(caller) => {
            ctx.agent()?
                .is_subscribed(&caller.agent_id, Some(server), id)
                .await
        }
        None => false,
    };
    let queued = receipt["deliveryStatus"] == "queued";
    let guidance = match (caller.is_some(), queued) {
        (true, queued) => {
            let receipt = match receipt["guidance"].as_str() {
                _ if !queued => "Dispatch acknowledged.",
                Some(guidance) => guidance,
                None => "Queued for delivery after the current turn ends.",
            };
            format!("{receipt} {}", send_guidance(ctx, scope, subscribed).await?)
        }
        (false, true) => QUEUED_PROMPT.to_owned(),
        (false, false) => "Dispatch acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs.".to_owned(),
    };
    let mut result = json!({
        "success":true,"status":agent["status"],"subscribed":subscribed,"guidance":guidance
    });
    for key in ["deliveryStatus", "activeTurnBehavior", "messageId"] {
        if receipt[key].is_string() {
            result[key] = receipt[key].clone();
        }
    }
    Ok(result)
}

async fn send(ctx: &ToolContext, scope: &ToolScope, args: Value) -> ToolResult {
    let args: SendPrompt = parse_args(args)?;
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
    let subscribed = match caller {
        Some(caller) => {
            service
                .is_subscribed(&caller.agent_id, None, &request.agent_id)
                .await
        }
        None => false,
    };
    let (receipt, status) = service.send_for_tool(request, title).await?;
    if let Some(disposition) = receipt.disposition {
        return Ok(ToolOutput::structured(json!({
            "success":true,"disposition":disposition,"status":status,"subscribed":subscribed,
            "guidance":receipt.guidance
        })));
    }
    let guidance = match caller {
        Some(_) => format!(
            "{} {}",
            receipt.guidance,
            send_guidance(ctx, scope, subscribed).await?
        ),
        None => QUEUED_PROMPT.to_owned(),
    };
    let result = json!({"success":true,"deliveryStatus":"queued","messageId":receipt.message_id,"activeTurnBehavior":receipt.behavior,
        "status":status,"subscribed":subscribed,"guidance":guidance});
    Ok(ToolOutput::structured(result))
}

async fn subscribe(ctx: &ToolContext, scope: &ToolScope, args: Value) -> ToolResult {
    let caller = scope
        .resolved_caller()?
        .ok_or("subscribe_agent requires an agent-scoped session")?;
    let service = ctx.agent()?;
    let (view, active) = if let Some(server) = ctx.other_host(&args)? {
        let permissions = &DaemonPermission::ALL;
        let host = ctx.hosts().open_session(&server, permissions).await;
        let mut host = host.map_err(|error| error.message)?;
        let agent = hosts::target(&mut host, &args).await;
        let agent = agent.map_err(|failure| failure.message)?;
        if agent["archivedAt"].is_string() {
            let id = agent["id"].as_str().unwrap_or_default();
            return Err(format!("Agent {id} is archived"));
        }
        service
            .subscribe_remote_agent(&caller.agent_id, &server, &agent, None)
            .await?
    } else {
        let args: Target = parse_args(args)?;
        let records = service.tool_records().await?;
        let target = resolve(&records, &args.agent_id)?;
        if target.id == caller.agent_id {
            return Err("An agent cannot subscribe to itself".into());
        }
        if target.archived_at.as_option().is_some() {
            return Err(format!("Agent {} is archived", target.id));
        }
        service
            .subscribe_agent(&caller.agent_id, &target.id)
            .await?
    };
    let guidance = if active {
        "Subscribed. This agent is currently active; you will be notified when it settles, errors, needs input, or closes. Call unsubscribe_agent to stop receiving updates."
    } else {
        "Subscribed. This agent is currently idle; you will be notified on future turns when it settles, errors, needs input, or closes while active. Call unsubscribe_agent to stop receiving updates."
    };
    Ok(ToolOutput::structured(json!({
        "subscription":entry(&view.record),"targetStatus":view.status,
        "targetWaitingOn":view.waiting_on.unwrap_or_default(),"guidance":guidance
    })))
}

fn entry(record: &AgentSubscription) -> Value {
    let mut entry = json!({
        "agentId":record.target_agent_id,
        "boundToParent":record.bound_to_parent,
        "createdAt":record.created_at,
    });
    if let Some(server) = &record.target_server_id {
        entry["serverId"] = json!(server);
    }
    entry
}

async fn unsubscribe(ctx: &ToolContext, scope: &ToolScope, args: Value) -> ToolResult {
    let caller = scope
        .resolved_caller()?
        .ok_or("unsubscribe_agent requires an agent-scoped session")?;
    let server = ctx.other_host(&args)?;
    let args: Target = parse_args(args)?;
    let service = ctx.agent()?;
    // A short ID names a subscribed agent before any other.
    let prefix = args.agent_id.trim().to_ascii_lowercase();
    let subscribed: Vec<String> = service
        .agent_subscriptions(&caller.agent_id)
        .await?
        .into_iter()
        .filter(|view| view.record.target_server_id == server)
        .map(|view| view.record.target_agent_id)
        .filter(|id| id.to_ascii_lowercase().starts_with(&prefix))
        .collect();
    let id = if let Some(server) = &server {
        // The host may be out of reach, so only the subscriptions tell what a short ID means.
        match subscribed.as_slice() {
            _ if prefix.is_empty() => return Err("Agent ID cannot be empty".into()),
            [] => args.agent_id.trim().to_owned(),
            [id] => id.clone(),
            many if many.contains(&prefix) => prefix,
            _ => {
                return Err(format!(
                    "Agent ID prefix \"{}\" is ambiguous on {server}. Pass a longer prefix or the full agent UUID.",
                    args.agent_id.trim()
                ));
            }
        }
    } else {
        let mut records = service.tool_records().await?;
        if !subscribed.is_empty() {
            records.retain(|record| subscribed.contains(&record.id));
        }
        resolve(&records, &args.agent_id)?.id.clone()
    };
    let unsubscribed = service
        .unsubscribe_agent(&caller.agent_id, server.as_deref(), &id)
        .await;
    let mut result = json!({"unsubscribed":unsubscribed,"agentId":id});
    if let Some(server) = server {
        result["serverId"] = json!(server);
    }
    Ok(ToolOutput::structured(result))
}

async fn list_subscriptions(ctx: &ToolContext, scope: &ToolScope) -> ToolResult {
    let caller = scope
        .resolved_caller()?
        .ok_or("list_agent_subscriptions requires an agent-scoped session")?;
    let views = ctx.agent()?.agent_subscriptions(&caller.agent_id).await?;
    let subscriptions: Vec<Value> = views
        .into_iter()
        .map(|view| {
            let mut entry = entry(&view.record);
            if let Some(title) = view.title {
                entry["title"] = json!(title);
            }
            if let Some(status) = view.status {
                entry["targetStatus"] = json!(status);
            }
            if let Some(waiting_on) = view.waiting_on.filter(|_| view.status.is_some()) {
                entry["targetWaitingOn"] = json!(waiting_on);
            }
            entry
        })
        .collect();
    Ok(ToolOutput::structured(
        json!({"subscriptions":subscriptions}),
    ))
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
    fn top_level_prompts_are_direct_and_have_no_subscription() {
        for tool in definitions(true)
            .into_iter()
            .filter(|tool| !tool.agent_only)
        {
            let properties = &tool.input_schema["properties"];
            if tool.name == "create_agent" {
                for key in ["detached", "subscribe"] {
                    let description = properties[key]["description"].as_str().unwrap();
                    assert!(description.starts_with("Agent-scoped only:"));
                }
            }
            if tool.name == "send_agent_prompt" {
                assert_eq!(
                    properties["activeTurnBehavior"]["enum"],
                    json!(["steer", "queue", "interrupt"])
                );
                assert!(tool.description.ends_with("The default is interrupt."));
            }
        }
    }
}
