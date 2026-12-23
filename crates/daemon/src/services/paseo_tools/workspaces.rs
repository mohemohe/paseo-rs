use super::{
    ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope, parse_args,
};
use serde_json::{Value, json};

use paseo_protocol::{
    OptionalNullable as Patch, WorkspaceCreateRequestPayload, WorkspaceCreateSource,
    WorkspaceDescriptor, WorkspaceKind,
};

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
        agent_only: false,
        group: ToolGroup::Orchestration,
        input_schema,
    }
}

pub(super) fn definitions() -> Vec<ToolDefinition> {
    let server = json!({"type":"string","minLength":1,"description":"Destination server ID from list_hosts; omit for this host."});
    vec![
        tool(
            "list_hosts",
            "List hosts",
            "Discover this host and registered destination hosts for fleet tools.",
            json!({}),
            &[],
        ),
        tool(
            "create_workspace",
            "Create workspace",
            "Create a workspace using an existing local checkout, a new Paseo-managed worktree, or a standalone Paseo-managed directory without a project.",
            json!({
                "serverId":server,
                "isolation":{"type":"string","enum":["local","worktree","managed"]},
                "path":{"type":"string","description":"Local directory or source checkout. Defaults to your current workspace. Local isolation adopts an existing directory and never creates one. Forbidden for managed isolation."},
                "projectId":{"type":"string","description":"Existing project id to own the workspace. Forbidden for managed isolation."},
                "title":{"type":"string","minLength":1},
                "background":{"type":"boolean","description":"Hide the workspace from the UI. Inherits your visibility when omitted. Omit unless the user asks for a specific value."},
                "mode":{"type":"string","enum":["branch-off","checkout-branch","checkout-pr"],"description":"Worktree creation mode. Defaults to branch-off."},
                "worktreeSlug":{"type":"string","minLength":1},
                "branchName":{"type":"string","minLength":1,"description":"New branch name for branch-off mode."},
                "baseBranch":{"type":"string","minLength":1,"description":"Base ref for branch-off mode. Defaults to the repository default branch. A bare branch name resolves remote-first (origin/<name>); pass refs/heads/<name> to branch from local commits."},
                "branch":{"type":"string","minLength":1,"description":"Existing branch for checkout-branch mode."},
                "prNumber":{"type":"integer","minimum":1,"description":"Pull request or change request number for checkout-pr mode."},
                "forge":{"type":"string","minLength":1,"description":"Forge for checkout-pr mode. Defaults to the source checkout."},
                "metadata":{"type":"object","description":"Optional structured metadata to attach to the workspace (top-level JSON keys; null values are omitted). Common keys include issues (array of issue URLs or refs) and body/summary/notes; any JSON-serializable custom keys are allowed."}
            }),
            &["isolation"],
        ),
        tool(
            "list_workspaces",
            "List workspaces",
            "List active workspaces as compact summaries. Supports search query, projectId, and cwd filtering, bounded by limit (default 20, max 100).",
            json!({
                "serverId":server,
                "query":{"type":"string","description":"Search query ranked across workspace name, title, branch, project, directory path, workspaceId, labels, and metadata."},
                "projectId":{"type":"string","minLength":1,"description":"Filter to an exact project ID."},
                "cwd":{"type":"string","minLength":1,"description":"Filter to exact or descendant directory path (expands leading ~)."},
                "includeBackground":{"type":"boolean","default":false,"description":"Include background workspaces (defaults to false)."},
                "limit":{"type":"integer","minimum":1,"maximum":100,"default":20,"description":"Maximum number of workspaces to return (default 20, max 100)."}
            }),
            &[],
        ),
        tool(
            "inspect_workspace",
            "Inspect workspace",
            "Inspect a single active workspace in full detail, including metadata, branches, labels, status, and timestamps. Omit workspaceId on the local host to inspect your current workspace.",
            json!({
                "serverId":server,
                "workspaceId":{"type":"string","minLength":1,"description":"Workspace ID to inspect. Omit on the local host to inspect your current workspace."}
            }),
            &[],
        ),
        tool(
            "archive_workspace",
            "Archive workspace",
            "Archive a workspace. If archiving would delete or interrupt something, the call fails and lists the warnings without changing anything. Report them to the user. Pass force: true only when the user agreed or the work is known to be disposable.",
            json!({
                "workspaceId":{"type":"string","minLength":1},
                "force":{"type":"boolean"}
            }),
            &["workspaceId"],
        ),
        tool(
            "rename_workspace",
            "Rename workspace",
            "Rename a workspace by setting its user-visible title. Omit workspaceId to rename your current workspace.",
            json!({
                "workspaceId":{"type":"string","minLength":1,"description":"Workspace id to rename. Omit to rename your current workspace."},
                "title":{"type":"string","minLength":1,"description":"New user-visible workspace title."}
            }),
            &["title"],
        ),
        tool(
            "update_workspace",
            "Update workspace",
            "Update a workspace's title and/or structured metadata. Omit workspaceId to update your current workspace. Metadata is a top-level patch where keys replace their values and null removes a key. Common keys include issues (array of issue URLs or refs) and body/summary/notes; any JSON-serializable custom keys are allowed.",
            json!({
                "serverId":server,
                "workspaceId":{"type":"string","minLength":1,"description":"Workspace id to update. Omit to update your current workspace."},
                "title":{"type":["string","null"],"minLength":1,"description":"New user-visible workspace title. Pass null to clear and revert to the derived name."},
                "metadata":{"type":"object","description":"Structured metadata patch (top-level keys replace; null removes a key). Common keys include issues (array of issue URLs or refs) and body/summary/notes; any JSON-serializable custom keys are allowed."}
            }),
            &[],
        ),
        tool(
            "list_workspace_scripts",
            "List workspace scripts",
            "List configured workspace scripts and their lifecycle, service port, active tunnel, health, and terminal ID.",
            json!({
                "workspaceId":{"type":"string","description":"Workspace ID whose configured scripts to list."}
            }),
            &["workspaceId"],
        ),
        tool(
            "start_workspace_script",
            "Start workspace script",
            "Start one configured workspace script through Paseo's managed workspace-script launcher.",
            json!({
                "workspaceId":{"type":"string","description":"Workspace ID containing the configured script."},
                "scriptName":{"type":"string","minLength":1,"description":"Configured paseo.json script name to start."}
            }),
            &["workspaceId", "scriptName"],
        ),
        tool(
            "stop_workspace_script",
            "Stop workspace script",
            "Stop a running workspace script through its supervised terminal lifecycle.",
            json!({
                "workspaceId":{"type":"string","description":"Workspace ID containing the running script."},
                "scriptName":{"type":"string","minLength":1,"description":"Configured paseo.json script name to stop."}
            }),
            &["workspaceId", "scriptName"],
        ),
    ]
}

fn isolation(row: &WorkspaceDescriptor) -> &'static str {
    if row.workspace_kind == WorkspaceKind::Worktree {
        "worktree"
    } else if row.project_id.is_null() {
        "managed"
    } else {
        "local"
    }
}

fn summary(row: &WorkspaceDescriptor) -> Value {
    let kind = match row.workspace_kind {
        WorkspaceKind::Checkout => WorkspaceKind::LocalCheckout,
        kind => kind,
    };
    let mut result = json!({
        "workspaceId":row.id,"projectId":row.project_id,"cwd":row.workspace_directory,
        "isolation":isolation(row),"kind":kind,"title":row.title.as_value(),
        "background":row.background.unwrap_or(false),"metadata":row.metadata.as_ref().cloned().unwrap_or_default()
    });
    if let Some(id) = &row.parent_workspace_id {
        result["parentWorkspaceId"] = json!(id);
    }
    result
}

fn inspect(row: &WorkspaceDescriptor) -> Value {
    let mut result = summary(row);
    result["project"] = json!(row.project_display_name);
    result["name"] = json!(row.name);
    result["branch"] = json!(row.branch.as_value());
    result["baseBranch"] = json!(row.base_branch.as_value());
    result["labels"] = json!(row.labels.as_deref().unwrap_or_default());
    result["status"] = json!(row.status);
    result["activityAt"] = json!(row.activity_at);
    result["createdAt"] = json!(row.created_at);
    result["updatedAt"] = json!(row.updated_at);
    result["lastUserMessageAt"] = json!(row.last_user_message_at.as_value());
    result
}

fn discovery(row: &WorkspaceDescriptor) -> Value {
    let updated = row
        .updated_at
        .as_ref()
        .or(row.activity_at.as_option())
        .or(row.created_at.as_ref());
    let mut result = json!({"workspaceId":row.id,"projectId":row.project_id,"project":row.project_display_name,
        "name":row.name,"cwd":row.workspace_directory,"isolation":isolation(row),
        "updatedAt":updated.map(String::as_str).unwrap_or_default()});
    if let Some(branch) = row.branch.as_value() {
        result["branch"] = json!(branch);
    }
    if row.background == Some(true) {
        result["background"] = json!(true);
    }
    if row.metadata.as_ref().is_some_and(|m| !m.is_empty()) {
        result["hasMetadata"] = json!(true);
    }
    result
}

fn optional<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, String> {
    args.get(key).cloned().map(parse_args).transpose()
}

fn nonempty<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    args.get(key)
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{key} must be a non-empty string"))
        })
        .transpose()
}

const WORKTREE_OPTIONS: &[&str] = &[
    "mode",
    "worktreeSlug",
    "branchName",
    "baseBranch",
    "branch",
    "prNumber",
    "forge",
];

fn create_request(
    scope: &ToolScope,
    args: &Value,
) -> Result<WorkspaceCreateRequestPayload, String> {
    let path = optional::<String>(args, "path")?.filter(|s| !s.trim().is_empty());
    let project_id = optional::<String>(args, "projectId")?;
    let reject = |keys: &[&str], mode: &str| {
        if let Some(key) = keys.iter().find(|key| args.get(**key).is_some()) {
            return Err(format!("{key} is not valid for {mode}"));
        }
        Ok(())
    };
    let source = match args["isolation"].as_str() {
        Some("local") => {
            reject(WORKTREE_OPTIONS, "local isolation")?;
            WorkspaceCreateSource::Directory {
                path: scope.resolve_cwd(path.as_deref())?,
                project_id,
            }
        }
        Some("worktree") => {
            let (action, reference, checkout_source) =
                match nonempty(args, "mode")?.unwrap_or("branch-off") {
                    "branch-off" => {
                        reject(&["branch", "prNumber", "forge"], "branch-off")?;
                        (
                            paseo_protocol::WorktreeAction::BranchOff,
                            nonempty(args, "baseBranch")?,
                            None,
                        )
                    }
                    "checkout-branch" => {
                        reject(
                            &["branchName", "baseBranch", "prNumber", "forge"],
                            "checkout-branch",
                        )?;
                        let branch = nonempty(args, "branch")?
                            .ok_or("branch is required for checkout-branch mode")?;
                        (paseo_protocol::WorktreeAction::Checkout, Some(branch), None)
                    }
                    "checkout-pr" => {
                        reject(&["branchName", "baseBranch", "branch"], "checkout-pr")?;
                        let number = args["prNumber"]
                            .as_u64()
                            .filter(|n| *n > 0)
                            .ok_or("A positive prNumber is required for checkout-pr mode")?;
                        let mut source = json!({"kind":"change_request","number":number});
                        if let Some(forge) = nonempty(args, "forge")? {
                            source["forge"] = json!(forge);
                        }
                        (
                            paseo_protocol::WorktreeAction::Checkout,
                            None,
                            Some(parse_args(source)?),
                        )
                    }
                    mode => return Err(format!("Unknown worktree mode: {mode}")),
                };
            WorkspaceCreateSource::Worktree {
                cwd: if path.is_some() || project_id.is_none() {
                    Some(scope.resolve_cwd(path.as_deref())?)
                } else {
                    None
                },
                project_id,
                action: Some(action),
                ref_name: reference.map(|s| parse_args(json!(s))).transpose()?,
                branch_name: nonempty(args, "branchName")?
                    .map(|s| parse_args(json!(s)))
                    .transpose()?,
                base_branch: None,
                checkout_source,
                github_pr_number: None,
                worktree_slug: nonempty(args, "worktreeSlug")?.map(str::to_owned),
            }
        }
        Some("managed") => {
            for key in ["path", "projectId"] {
                if args.get(key).is_some() {
                    return Err(format!("{key} cannot be set when isolation is managed"));
                }
            }
            reject(WORKTREE_OPTIONS, "managed isolation")?;
            WorkspaceCreateSource::ManagedDirectory {}
        }
        _ => return Err("isolation must be local, worktree or managed".into()),
    };
    Ok(WorkspaceCreateRequestPayload {
        request_id: uuid::Uuid::new_v4().to_string(),
        caller_agent_id: scope
            .resolved_caller()?
            .map(|caller| caller.agent_id.clone()),
        title: nonempty(args, "title")?.map(str::to_owned),
        metadata: optional(args, "metadata")?,
        background: optional(args, "background")?,
        source,
        workspace_id: None,
        agent: None,
        subscribe: None,
        idempotency_key: None,
        first_agent_context: None,
        internal: None,
    })
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "list_hosts"
        | "create_workspace"
        | "list_workspaces"
        | "inspect_workspace"
        | "archive_workspace"
        | "rename_workspace"
        | "update_workspace"
        | "list_workspace_scripts"
        | "start_workspace_script"
        | "stop_workspace_script" => Some(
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
    ctx.check_server_id(optional::<String>(&args, "serverId")?.as_deref())?;
    if name == "list_hosts" {
        let id = ctx.server_id();
        return Ok(
            json!({"self":{"serverId":id,"label":ctx.info.hostname.as_deref().unwrap_or(id)},"hosts":[]}),
        );
    }
    let service = ctx.workspace()?;
    if name == "create_workspace" {
        let row = service
            .update_publisher()
            .create_schedule_workspace(create_request(scope, &args)?)
            .await?;
        return Ok(summary(&row));
    }
    if name == "list_workspaces" {
        let limit = optional::<u64>(&args, "limit")?.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err("limit must be between 1 and 100".into());
        }
        let mut filter = json!({});
        for key in ["cwd", "projectId", "query", "includeBackground"] {
            if let Some(value) = args.get(key) {
                filter[key] = value.clone();
            }
        }
        let request = parse_args(json!({"requestId":"","filter":filter,"page":{"limit":limit}}))?;
        let (rows, page) = service.tool_list_workspaces(request).await?;
        return Ok(
            json!({"workspaces":rows.iter().map(discovery).collect::<Vec<_>>(),
            "totalCount":page.total_count,"hasMore":page.has_more}),
        );
    }
    let id = nonempty(&args, "workspaceId")?;
    let id = match name {
        "inspect_workspace" | "rename_workspace" | "update_workspace" if id.is_none() => scope
            .resolved_caller()?
            .ok_or("workspaceId is required outside an agent-scoped session")?
            .workspace_id
            .as_deref(),
        _ => id,
    }
    .ok_or("workspaceId is required")?;
    match name {
        "inspect_workspace" => Ok(inspect(&service.tool_inspect_workspace(id).await?)),
        "rename_workspace" => {
            let title = nonempty(&args, "title")?.ok_or("title is required")?;
            service
                .tool_update_workspace(id, Patch::Value(title.to_owned()), None)
                .await?;
            Ok(json!({"success":true,"workspaceId":id,"title":title}))
        }
        "update_workspace" => {
            let title = match args.get("title") {
                None => Patch::Missing,
                Some(Value::Null) => Patch::Null,
                Some(_) => Patch::Value(
                    nonempty(&args, "title")?
                        .ok_or("title is required")?
                        .to_owned(),
                ),
            };
            let metadata = optional(&args, "metadata")?;
            if title.is_missing() && metadata.is_none() {
                return Err("Specify at least one field to update: title or metadata".into());
            }
            Ok(summary(
                &service.tool_update_workspace(id, title, metadata).await?,
            ))
        }
        "archive_workspace" => {
            let force = optional(&args, "force")?.unwrap_or(false);
            let (ids, removed, left) = service
                .tool_archive_workspace(
                    ctx.agent()?,
                    id,
                    force,
                    match scope {
                        ToolScope::Agent(caller) => Some(caller.agent_id.clone()),
                        _ => None,
                    },
                )
                .await?;
            let mut result =
                json!({"workspaceId":id,"archivedAgentIds":ids,"removedDirectory":removed});
            if let Some(left) = left {
                result["directoryLeftBehind"] = json!(left);
            }
            Ok(result)
        }
        "list_workspace_scripts" => Ok(json!({"scripts":service.tool_scripts(id).await?})),
        "start_workspace_script" | "stop_workspace_script" => {
            let script = nonempty(&args, "scriptName")?.ok_or("scriptName is required")?;
            Ok(
                json!({"script":service.tool_change_script(id,script,name=="start_workspace_script").await?}),
            )
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_workspace_requires_a_path_or_worktree_project() {
        let scope = ToolScope::TopLevel;
        assert_eq!(scope.resolve_cwd(None).unwrap_err(), "cwd is required");
        assert_eq!(scope.resolve_cwd(Some(" ./repo ")).unwrap(), "./repo");
        let request = create_request(
            &scope,
            &json!({"isolation": "worktree", "projectId": "project"}),
        )
        .unwrap();
        assert!(request.caller_agent_id.is_none());
        assert!(matches!(
            request.source,
            WorkspaceCreateSource::Worktree { cwd: None, .. }
        ));
    }

    #[test]
    fn unknown_caller_cannot_supply_a_scoped_cwd() {
        let scope = ToolScope::UnknownAgent("missing".into());
        assert_eq!(
            scope.resolve_cwd(Some("./repo")).unwrap_err(),
            "Parent agent missing not found"
        );
    }
}
