use super::{
    ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope, parse_args,
};
use paseo_core::agent_storage::StoredAgentRecord;
use paseo_protocol::{AgentConfigApply, AgentSnapshot, OptionalNullable, ProviderOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub(super) fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> ToolDefinition {
    ToolDefinition {
        name,
        title: Some(title),
        description,
        agent_only: false,
        group: ToolGroup::Orchestration,
        input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":name == "create_agent"}),
    }
}

pub(super) fn definitions() -> Vec<ToolDefinition> {
    let id = json!({"type":"string","description":"Full agent UUID or a unique ID prefix (for example, from list_agents or paseo ls)."});
    let server = json!({"type":"string","minLength":1,"description":"Destination server ID from list_hosts; omit for this host."});
    let target = json!({"agentId":id});
    let required = &["agentId"];
    let string = json!({"type":"string"});
    let settings = json!({"type":"object","additionalProperties":false,"description":"Runtime settings to apply to the agent.","properties":{
        "modeId":{"type":"string","description":"Session mode ID."},
        "model":{"type":["string","null"],"description":"Model ID. Pass null to clear."},
        "thinkingOptionId":{"type":["string","null"],"description":"Thinking option ID. Pass null to clear."},
        "features":{"type":"object","additionalProperties":{},"description":"Provider-specific feature values, for example { fast_mode: true } for Codex."}
    }});
    let response = json!({"oneOf":[
        {"type":"object","required":["behavior"],"properties":{"behavior":{"const":"allow"},"selectedActionId":string,"updatedInput":{"type":"object"},"updatedPermissions":{"type":"array","items":{"type":"object"}}}},
        {"type":"object","required":["behavior"],"properties":{"behavior":{"const":"deny"},"selectedActionId":string,"message":string,"interrupt":{"type":"boolean"}}}
    ]});
    vec![
        tool(
            "get_agent_status",
            "Get agent status",
            "Return the latest snapshot for an agent, including lifecycle state, capabilities, and pending permissions.",
            json!({"agentId":id,"serverId":server}),
            required,
        ),
        tool(
            "list_agents",
            "List agents",
            "List recent agents as compact summaries across the host. Supports search query, workspaceId, cwd, statuses, and labels filtering, bounded by limit (default 20, max 100).",
            json!({
                "serverId":server,
                "query":{"type":"string","description":"Search query ranked across title, ID, directory path, workspace name, branch, project name, and provider/model."},
                "workspaceId":{"type":"string","minLength":1,"description":"Filter to an exact workspace ID."},
                "cwd":{"type":"string","minLength":1,"description":"Filter to exact or descendant directory path (expands leading ~)."},
                "statuses":{"type":"array","items":{"type":"string","enum":["initializing","idle","running","error","closed"]},"description":"Filter by agent lifecycle status."},
                "labels":{"type":"object","additionalProperties":string,"description":"Filter by exact label key=value pairs."},
                "includeArchived":{"type":"boolean","default":false,"description":"Include archived agents (defaults to false)."},
                "includeBackground":{"type":"boolean","default":false,"description":"Include background agents and agents in background workspaces (defaults to false)."},
                "limit":{"type":"integer","minimum":1,"maximum":100,"default":20,"description":"Maximum number of agents to return (default 20, max 100)."}
            }),
            &[],
        ),
        tool(
            "cancel_agent",
            "Cancel agent run",
            "Abort the agent's current run but keep the agent alive for future tasks.",
            target.clone(),
            required,
        ),
        tool(
            "archive_agent",
            "Archive agent",
            "Archive an agent (soft-delete). The agent is interrupted if running and removed from the active list.",
            target.clone(),
            required,
        ),
        tool(
            "kill_agent",
            "Kill agent",
            "Terminate an agent session permanently.",
            target,
            required,
        ),
        tool(
            "update_agent",
            "Update agent",
            "Update an agent name, labels, and/or runtime settings.",
            json!({"agentId":id,"name":string,"labels":{"type":"object","additionalProperties":string,"description":"Labels to set on the agent"},"settings":settings}),
            required,
        ),
        tool(
            "get_agent_activity",
            "Get agent activity",
            "Return recent agent timeline entries as a curated summary.",
            json!({"serverId":server,"agentId":id,"limit":{"type":"number","description":"Optional limit for number of activities to include (most recent first)."}}),
            required,
        ),
        tool(
            "set_agent_mode",
            "Set agent session mode",
            "Switch the agent's session mode (plan, bypassPermissions, read-only, auto, etc.).",
            json!({"agentId":id,"modeId":string}),
            &["agentId", "modeId"],
        ),
        tool(
            "list_pending_permissions",
            "List pending permissions",
            "Return all pending permission requests across all agents with the normalized payloads.",
            json!({}),
            &[],
        ),
        tool(
            "respond_to_permission",
            "Respond to permission",
            "Approve or deny a pending permission request with an AgentManager-compatible response payload.",
            json!({"agentId":id,"requestId":string,"response":response}),
            &["agentId", "requestId", "response"],
        ),
    ]
}

fn discovery(mut a: AgentSnapshot) -> Value {
    let model = a
        .runtime_info
        .as_ref()
        .and_then(|r| r.model.as_value())
        .or(a.model.as_option())
        .filter(|m| !m.is_empty());
    let provider = match model {
        Some(model) => format!("{}/{model}", a.provider),
        None => a.provider,
    };
    let mut item = json!({"agentId":a.id,"title":a.title.into_option().unwrap_or_default(),"status":a.status,"provider":provider,"cwd":a.cwd,"updatedAt":a.updated_at});
    if let Some(workspace) = a.workspace_id {
        item["workspaceId"] = json!(workspace);
    }
    if a.requires_attention == Some(true) {
        item["requiresAttention"] = json!(true);
    }
    if let Some(reason) = a.attention_reason.as_value() {
        item["attentionReason"] = json!(reason);
    }
    if a.background == Some(true) {
        item["background"] = json!(true);
    }
    if let Some(date) = a.archived_at.as_value() {
        item["archivedAt"] = json!(date);
    }
    a.labels
        .retain(|k, _| !k.starts_with("paseo.open-agent-tab."));
    if !a.labels.is_empty() {
        item["labels"] = json!(a.labels);
    }
    item
}

pub(super) fn resolve<'a>(
    records: &'a [StoredAgentRecord],
    id: &str,
) -> Result<&'a StoredAgentRecord, String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("Agent ID cannot be empty".into());
    }
    if let Some(record) = records.iter().find(|r| r.id.eq_ignore_ascii_case(id)) {
        return Ok(record);
    }
    let prefix = id.to_ascii_lowercase();
    let mut matches = records
        .iter()
        .filter(|r| r.id.to_ascii_lowercase().starts_with(&prefix));
    let record = matches
        .next()
        .ok_or_else(|| format!("Agent {id} not found"))?;
    if matches.next().is_some() {
        return Err(format!(
            "Agent ID prefix \"{id}\" is ambiguous. Pass a longer prefix or the full agent UUID."
        ));
    }
    Ok(record)
}

fn descendant(
    records: &[StoredAgentRecord],
    target: &StoredAgentRecord,
    caller: &str,
    server: &str,
) -> bool {
    let mut current = target;
    let mut seen = HashSet::new();
    while current.id != caller && seen.insert(current.id.as_str()) {
        if current
            .labels
            .get("paseo.parent-server-id")
            .is_some_and(|s| !s.trim().is_empty() && s.trim() != server)
        {
            return false;
        }
        let Some(parent) = current
            .labels
            .get("paseo.parent-agent-id")
            .map(|id| id.trim())
        else {
            return false;
        };
        if parent == caller {
            return true;
        }
        let Some(next) = records.iter().find(|r| r.id == parent) else {
            return false;
        };
        current = next;
    }
    false
}

pub(super) fn check_labels(labels: &BTreeMap<String, String>) -> Result<(), String> {
    if let Some(key) = labels
        .keys()
        .find(|k| k.trim().to_ascii_lowercase().starts_with("paseo."))
    {
        return Err(format!(
            "Agent callers cannot write reserved Paseo labels: {key}"
        ));
    }
    Ok(())
}

fn check_mode(snapshot: &AgentSnapshot, target: &str) -> Result<(), String> {
    let current = snapshot
        .current_mode_id
        .as_option()
        .map(String::as_str)
        .unwrap_or("default");
    let mode = |id: &str| snapshot.available_modes.iter().find(|m| m.id == id);
    let unattended = |id: &str| mode(id).is_some_and(|m| m.is_unattended == Some(true));
    let rank = |id: &str| match mode(id)?.color_tier.as_deref()? {
        "planning" => Some(1),
        "safe" => Some(2),
        "moderate" => Some(3),
        "dangerous" => Some(4),
        _ => None,
    };
    if current == target
        || unattended(current)
        || (!unattended(target) && matches!((rank(current),rank(target)),(Some(a),Some(b)) if b<=a))
    {
        return Ok(());
    }
    Err(format!(
        "Agent caller in mode '{current}' cannot switch itself to more permissive or unclassified mode '{target}'"
    ))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    mode_id: Option<String>,
    #[serde(default)]
    model: OptionalNullable<String>,
    #[serde(default)]
    thinking_option_id: OptionalNullable<String>,
    features: Option<ProviderOptions>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    name: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    settings: Option<Settings>,
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "list_agents"
        | "get_agent_status"
        | "cancel_agent"
        | "archive_agent"
        | "kill_agent"
        | "update_agent"
        | "get_agent_activity"
        | "set_agent_mode"
        | "list_pending_permissions"
        | "respond_to_permission" => Some(run(ctx, scope, name, args).await),
        _ => None,
    }
}

async fn run(ctx: &ToolContext, scope: &ToolScope, name: &str, args: Value) -> ToolResult {
    let service = ctx.agent()?;
    let output = ToolOutput::structured;
    if let Some(server) = args.get("serverId") {
        ctx.check_server_id(Some(&parse_args::<String>(server.clone())?))?;
    }
    if name == "list_agents" {
        let limit = args
            .get("limit")
            .map(|v| parse_args::<usize>(v.clone()))
            .transpose()?
            .unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err("limit must be between 1 and 100".into());
        }
        let mut filter = json!({});
        for key in [
            "query",
            "workspaceId",
            "cwd",
            "labels",
            "statuses",
            "includeArchived",
            "includeBackground",
        ] {
            if let Some(value) = args.get(key) {
                if matches!(key, "workspaceId" | "cwd") && value == "" {
                    return Err(format!("{key} cannot be empty"));
                }
                filter[key] = value.clone();
            }
        }
        let request = parse_args(
            json!({"requestId":"paseo","order":"attention","filter":filter,"page":{"limit":limit}}),
        )?;
        let (agents, page) = service.tool_directory(request).await?;
        return Ok(output(
            json!({"agents":agents.into_iter().map(discovery).collect::<Vec<_>>(),"totalCount":page.total_count,"hasMore":page.has_more}),
        ));
    }
    let records = service.tool_records().await?;
    let is_child = |target: &StoredAgentRecord, caller: &str| {
        descendant(&records, target, caller, ctx.server_id())
    };
    if name == "list_pending_permissions" {
        let caller = scope.resolved_caller()?;
        let mut permissions = Vec::new();
        for record in records
            .iter()
            .filter(|r| caller.is_none_or(|c| is_child(r, &c.agent_id)))
        {
            let a = service.tool_snapshot(record).await;
            for request in a.pending_permissions {
                permissions.push(json!({"agentId":a.id,"status":a.status,"request":request}));
            }
        }
        return Ok(output(json!({"permissions":permissions})));
    }
    let record = resolve(&records, &parse_args::<String>(args["agentId"].clone())?)?;
    let id = &record.id;
    match name {
        "get_agent_status" => {
            let snapshot = service.tool_snapshot(record).await;
            return Ok(output(
                json!({"status":snapshot.status,"snapshot":snapshot}),
            ));
        }
        "get_agent_activity" => {
            let limit = args
                .get("limit")
                .map(|n| parse_args::<f64>(n.clone()))
                .transpose()?
                .unwrap_or_default() as usize;
            let (count, content) = service.activity_for_tool(id, limit).await?;
            let mode = service.tool_snapshot(record).await.current_mode_id;
            return Ok(output(
                json!({"agentId":id,"updateCount":count,"currentModeId":mode,"content":content}),
            ));
        }
        "archive_agent" | "kill_agent"
            if scope.resolved_caller()?.is_some_and(|c| id == &c.agent_id) =>
        {
            return Err(format!("Agent {id} cannot call {name} on itself"));
        }
        "cancel_agent" => {
            return Ok(output(
                json!({"success":service.interrupt_agent(id).await?}),
            ));
        }
        "archive_agent" => {
            let actor = scope
                .resolved_caller()?
                .map(|caller| caller.agent_id.clone());
            service.archive_for_tool(id, actor).await?;
        }
        "kill_agent" => service.retire_for_tool(id).await?,
        "update_agent" | "set_agent_mode" => {
            let update: Update = if name == "set_agent_mode" {
                let mode: String = parse_args(args["modeId"].clone())?;
                parse_args(json!({"settings":{"modeId":mode}}))?
            } else {
                parse_args(args)?
            };
            let caller = scope.resolved_caller()?;
            if caller.is_some() {
                check_labels(&update.labels)?;
            }
            if let Some(settings) = update.settings {
                if caller.is_some_and(|c| id == &c.agent_id)
                    && let Some(mode) = &settings.mode_id
                {
                    check_mode(&service.tool_snapshot(record).await, mode)?;
                }
                let config = AgentConfigApply {
                    mode_id: settings.mode_id.clone(),
                    model_id: settings.model,
                    thinking_option_id: settings.thinking_option_id,
                    options: settings.features,
                    feature_values: None,
                };
                service.configure_for_tool(id, config).await?;
                if name == "set_agent_mode" {
                    return Ok(output(json!({"success":true,"newMode":settings.mode_id})));
                }
            }
            service
                .update_for_tool(id, update.name, update.labels)
                .await?;
        }
        "respond_to_permission" => {
            if let Some(caller) = scope.resolved_caller()?
                && !is_child(record, &caller.agent_id)
            {
                return Err(format!(
                    "Agent {} is not allowed to respond to permissions for agent {id}: target must be a descendant agent",
                    caller.agent_id
                ));
            }
            let request: String = parse_args(args["requestId"].clone())?;
            service
                .answer_agent_permission(id, &request, parse_args(args["response"].clone())?)
                .await?;
        }
        _ => unreachable!(),
    }
    Ok(output(json!({"success":true})))
}
