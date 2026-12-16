use super::{
    ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope, parse_args,
};
use crate::services::schedule::service::ScheduleService;
use paseo_protocol::{
    OptionalNullable as Patch, ScheduleCadence, ScheduleCreateRequestPayload, ScheduleCreateTarget,
    ScheduleNewAgentConfig, ScheduleNewAgentConfigPatch, ScheduleTarget,
    ScheduleUpdateRequestPayload,
};
use serde_json::{Value, json};

fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> ToolDefinition {
    let mut input_schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":properties});
    if !required.is_empty() {
        input_schema["required"] = json!(required);
    }
    ToolDefinition {
        name,
        title: Some(title),
        description,
        agent_only: matches!(name, "create_heartbeat" | "delete_heartbeat"),
        group: ToolGroup::Schedules,
        input_schema,
    }
}

pub(super) fn definitions(top_level: bool) -> Vec<ToolDefinition> {
    let heartbeat = json!({
        "prompt":{"type":"string","minLength":1},
        "cron":{"type":"string","minLength":1},
        "timezone":{"type":"string","minLength":1,"description":"IANA time zone for the cron cadence. For example: America/New_York."},
        "name":{"type":"string"},
        "maxRuns":{"type":"integer","minimum":1},
        "expiresIn":{"type":"string"}
    });
    let mut create = heartbeat.clone();
    create["provider"] = json!({"type":"string","description":"Provider, or provider/model (for example: codex or codex/gpt-5.4). Defaults to the caller's provider in an agent-scoped session."});
    create["cwd"] = json!({"type":"string"});
    create["isolation"] = json!({"type":"string","enum":["local","worktree"]});
    create["archiveOnFinish"] = json!({"type":"boolean","description":"Archive each run's workspace and agent when the run ends. Defaults to true; pass false to keep them active."});
    let update = json!({
        "id":{"type":"string"},
        "cron":{"type":"string","description":"New cron expression."},
        "timezone":{"type":"string","minLength":1,"description":"IANA time zone for cron cadence; requires cron. For example: America/New_York."},
        "name":{"type":["string","null"],"description":"New name (null to clear)."},
        "prompt":{"type":"string","minLength":1,"description":"New prompt text."},
        "maxRuns":{"type":["integer","null"],"minimum":1,"description":"New max runs limit (null to clear)."},
        "provider":{"type":"string","minLength":1,"description":"New provider for new-agent target."},
        "model":{"type":["string","null"],"minLength":1,"description":"New model for new-agent target (null to clear)."},
        "mode":{"type":["string","null"],"minLength":1,"description":"New mode for new-agent target (null to clear)."},
        "cwd":{"type":"string","minLength":1,"description":"New cwd for new-agent target."},
        "archiveOnFinish":{"type":"boolean","description":"Archive the workspace and agent of later runs when each run ends."},
        "expiresIn":{"type":"string","description":"New relative expiry duration (for example: 1h, 2d)."},
        "clearExpires":{"type":"boolean","description":"Clear any schedule expiry."}
    });
    let by_id = |name, title, description| {
        let mut id = json!({"type":"string"});
        if matches!(name, "delete_heartbeat" | "run_schedule_once") {
            id["minLength"] = json!(1);
        }
        tool(name, title, description, json!({"id":id}), &["id"])
    };
    vec![
        tool(
            "create_schedule",
            "Create schedule",
            "Create a recurring schedule that starts a new agent on a cron cadence.",
            create,
            if top_level {
                &["prompt", "cron", "provider"]
            } else {
                &["prompt", "cron"]
            },
        ),
        tool(
            "create_heartbeat",
            "Create heartbeat",
            "Create a recurring heartbeat that sends you a prompt on a cron cadence.",
            heartbeat,
            &["prompt", "cron"],
        ),
        by_id(
            "delete_heartbeat",
            "Delete heartbeat",
            "Delete one of your heartbeats.",
        ),
        tool(
            "list_schedules",
            "List schedules",
            "List all schedules managed by the daemon.",
            json!({}),
            &[],
        ),
        by_id(
            "inspect_schedule",
            "Inspect schedule",
            "Inspect a schedule and its run history.",
        ),
        by_id(
            "pause_schedule",
            "Pause schedule",
            "Pause an active schedule.",
        ),
        by_id(
            "resume_schedule",
            "Resume schedule",
            "Resume a paused schedule.",
        ),
        by_id(
            "delete_schedule",
            "Delete schedule",
            "Delete a schedule permanently.",
        ),
        tool(
            "update_schedule",
            "Update schedule",
            "Update an existing schedule. Only provided fields are changed; omitted fields remain unchanged.",
            update,
            &["id"],
        ),
        by_id(
            "schedule_logs",
            "Schedule logs",
            "Get the run history (logs) for a schedule.",
        ),
        by_id(
            "run_schedule_once",
            "Run schedule once",
            "Run a schedule immediately without changing its cron cadence.",
        ),
    ]
}

fn optional<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, String> {
    args.get(key).cloned().map(parse_args).transpose()
}

fn patch<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<Patch<T>, String> {
    Ok(optional(args, key)?.unwrap_or(Patch::Missing))
}

fn seconds(input: &Value) -> Result<u64, String> {
    if let Some(n) = input.as_u64() {
        return Ok(n);
    }
    let invalid =
        || format!("Invalid duration format: {input}. Use formats like: 5m, 30s, 1h, 2h30m");
    let mut rest = input.as_str().ok_or_else(invalid)?.trim();
    if rest.bytes().all(|b| b.is_ascii_digit()) {
        return rest.parse().map_err(|_| invalid());
    }
    let mut total = 0u64;
    while !rest.is_empty() {
        let index = rest
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(invalid)?;
        let n = rest[..index].parse::<u64>().map_err(|_| invalid())?;
        let factor = match rest.as_bytes()[index] {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            _ => return Err(invalid()),
        };
        total = total
            .checked_add(n.checked_mul(factor).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        rest = &rest[index + 1..];
    }
    Ok(total)
}

fn legacy_cron(value: &Value) -> Result<String, String> {
    let s = seconds(value)?;
    match s {
        1..3600 if s.is_multiple_of(60) && 3600_u64.is_multiple_of(s) => {
            Ok(format!("*/{} * * * *", s / 60))
        }
        3600 => Ok("0 * * * *".into()),
        3601..86400 if s.is_multiple_of(3600) && 86400_u64.is_multiple_of(s) => {
            Ok(format!("0 */{} * * *", s / 3600))
        }
        86400 => Ok("0 0 * * *".into()),
        _ => Err(format!(
            "{value} cannot be represented faithfully by five-field cron"
        )),
    }
}

fn cadence(args: &Value, update: bool) -> Result<Option<ScheduleCadence>, String> {
    let mut cron = optional::<String>(args, "cron")?;
    let timezone = optional(args, "timezone")?;
    if timezone.is_some() && cron.is_none() {
        return Err("timezone can only be used with cron".into());
    }
    if update && let Some(every) = args.get("every") {
        if cron.is_some() {
            return Err("Specify at most one of every or cron".into());
        }
        cron = Some(legacy_cron(every)?);
    }
    Ok(cron.map(|expression| ScheduleCadence::Cron {
        expression,
        timezone,
    }))
}

fn provider_model(input: &str) -> Result<(String, Option<String>), String> {
    let (provider, model) = match input.split_once('/') {
        Some((p, m)) if !m.trim().is_empty() => (p.trim(), Some(m.trim().to_owned())),
        Some(_) => return Err("provider must be <provider> or <provider>/<model>".into()),
        None => (input.trim(), None),
    };
    if provider != "claude" {
        return Err(format!(
            "Unsupported schedule provider '{provider}': only claude is supported"
        ));
    }
    Ok((provider.to_owned(), model))
}

async fn new_target(
    ctx: &ToolContext,
    scope: &ToolScope,
    args: &Value,
) -> Result<ScheduleCreateTarget, String> {
    let caller = scope.resolved_caller()?;
    let (config, last_mode_id) = if let Some(caller) = caller {
        let record = ctx
            .agent()?
            .schedule_target(&caller.agent_id)
            .await?
            .ok_or("Caller agent not found")?;
        (
            record.config.into_option().unwrap_or_default(),
            record.last_mode_id.into_option(),
        )
    } else {
        Default::default()
    };
    let (provider, model) = match optional::<String>(args, "provider")? {
        Some(input) if caller.is_some() || !input.trim().is_empty() => provider_model(&input)?,
        _ => (
            caller
                .ok_or("provider is required when target is new-agent")?
                .provider_id
                .to_owned(),
            config.model.into_option(),
        ),
    };
    let cwd = match optional::<String>(args, "cwd")?.filter(|s| !s.trim().is_empty()) {
        Some(input) => paseo_core::workspace_provisioning::expand_tilde(input.trim()),
        None => match caller {
            Some(caller) => caller.cwd.clone(),
            None => std::env::current_dir()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned(),
        },
    };
    Ok(ScheduleCreateTarget::NewAgent {
        config: Box::new(ScheduleNewAgentConfig {
            provider,
            cwd,
            model,
            mode_id: last_mode_id.or_else(|| config.mode_id.into_option()),
            thinking_option_id: config.thinking_option_id.into_option(),
            provider_options: config
                .provider_options
                .into_option()
                .map(|map| map.into_iter().collect()),
            system_prompt: config.system_prompt.into_option(),
            mcp_servers: config
                .mcp_servers
                .into_option()
                .map(|map| map.into_iter().collect()),
            isolation: optional(args, "isolation")?,
            archive_on_finish: optional(args, "archiveOnFinish")?,
            title: Patch::Missing,
            feature_values: None,
            extra: Default::default(),
        }),
    })
}

fn expiry(service: &ScheduleService, args: &Value) -> Result<Option<String>, String> {
    args.get("expiresIn")
        .map(|value| service.expiry_after(seconds(value)?))
        .transpose()
}

fn update_request(
    service: &ScheduleService,
    id: String,
    args: &Value,
) -> Result<ScheduleUpdateRequestPayload, String> {
    let expires_at = if optional(args, "clearExpires")?.unwrap_or(false) {
        if args.get("expiresIn").is_some() {
            return Err("Specify at most one of expiresIn or clearExpires".into());
        }
        Patch::Null
    } else {
        expiry(service, args)?.map_or(Patch::Missing, Patch::Value)
    };
    let mut model = patch::<String>(args, "model")?;
    let mut provider = None;
    if let Some(input) = optional::<String>(args, "provider")? {
        let (name, inline) = provider_model(&input)?;
        provider = Some(name);
        if let Some(inline) = inline {
            match &model {
                Patch::Null => return Err("provider specifies a model but model is null".into()),
                Patch::Value(m) if m.trim() != inline => {
                    return Err("Conflicting model values provided".into());
                }
                _ => model = Patch::Value(inline),
            }
        }
    }
    Ok(ScheduleUpdateRequestPayload {
        request_id: String::new(),
        schedule_id: id,
        cadence: cadence(args, true)?,
        name: patch(args, "name")?,
        prompt: optional(args, "prompt")?,
        max_runs: patch(args, "maxRuns")?,
        expires_at,
        new_agent_config: Some(ScheduleNewAgentConfigPatch {
            provider,
            model,
            mode_id: patch(args, "mode")?,
            cwd: optional(args, "cwd")?,
            archive_on_finish: optional(args, "archiveOnFinish")?,
            thinking_option_id: Patch::Missing,
            isolation: None,
        }),
    })
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "create_schedule" | "create_heartbeat" | "list_schedules" | "inspect_schedule"
        | "pause_schedule" | "resume_schedule" | "delete_schedule" | "delete_heartbeat"
        | "schedule_logs" | "update_schedule" | "run_schedule_once" => Some(
            execute(ctx, scope, name, args)
                .await
                .map(ToolOutput::structured),
        ),
        _ => None,
    }
}

async fn execute(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    if !args.is_object() {
        return Err("Expected tool arguments object".into());
    }
    let heartbeat_owner = match name {
        "create_heartbeat" | "delete_heartbeat" => Some(&scope.require(name)?.agent_id),
        _ => None,
    };
    let service = ctx.schedule()?;
    if name == "list_schedules" {
        let mut schedules = service.list().await?;
        schedules.retain(|s| matches!(s.target, ScheduleTarget::NewAgent { .. }));
        return Ok(json!({"schedules":schedules}));
    }
    if matches!(name, "create_schedule" | "create_heartbeat") {
        let target = if let Some(owner) = heartbeat_owner {
            ScheduleCreateTarget::Agent {
                agent_id: owner.clone(),
            }
        } else {
            new_target(ctx, scope, &args).await?
        };
        let request = ScheduleCreateRequestPayload {
            request_id: String::new(),
            prompt: optional(&args, "prompt")?.ok_or("prompt is required")?,
            cadence: cadence(&args, false)?.ok_or("cron is required")?,
            target,
            name: optional(&args, "name")?,
            max_runs: optional(&args, "maxRuns")?,
            expires_at: expiry(&service, &args)?,
            run_on_create: None,
        };
        return Ok(json!(service.create_or_replace(request).await?));
    }

    let id = optional::<String>(&args, "id")?.ok_or("id is required")?;
    let schedule = service.inspect(id.clone()).await?;
    match (&schedule.target, name) {
        (ScheduleTarget::Agent { agent_id }, "delete_heartbeat")
            if heartbeat_owner == Some(agent_id) => {}
        (_, "delete_heartbeat") => return Err(format!("Heartbeat not found: {id}")),
        (ScheduleTarget::Agent { .. }, _) => return Err(format!("Schedule not found: {id}")),
        _ => {}
    }
    match name {
        "inspect_schedule" => return Ok(json!(schedule)),
        "schedule_logs" => return Ok(json!({"runs":service.logs(id).await?})),
        "run_schedule_once" => return Ok(json!(service.run_once(id).await?)),
        "update_schedule" => {
            return Ok(json!(
                service.update(update_request(&service, id, &args)?).await?
            ));
        }
        "pause_schedule" => {
            service.pause(id).await?;
        }
        "resume_schedule" => {
            service.resume(id).await?;
        }
        "delete_schedule" | "delete_heartbeat" => {
            service.delete(id).await?;
        }
        _ => unreachable!(),
    }
    Ok(json!({"success":true}))
}
