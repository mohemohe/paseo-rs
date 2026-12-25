//! The host tools on another host (upstream `host-operations`). The host runs them with what the
//! caller may do; what follows from who the caller is gets settled here, because only this
//! daemon knows its agents.
use super::{ToolContext, ToolOutput, ToolResult, ToolScope, agent_messaging, agents};
use super::{workspaces, workspaces::nonempty};
use crate::services::agent::{select_agents, summarize_activity};
use crate::services::connected_hosts::HostClient;
use crate::services::workspace::select_workspaces;
use paseo_protocol::{
    AgentDirectoryResponseEntry, AgentSnapshot, DaemonPermission, HostErrorInfo,
    PROJECTLESS_WORKSPACES_FEATURE, WorkspaceDescriptor,
};
use serde_json::{Map, Value, json};

pub(super) struct Failure {
    pub(super) message: String,
    code: Option<String>,
}

impl From<HostErrorInfo> for Failure {
    fn from(error: HostErrorInfo) -> Self {
        Self {
            message: error.message,
            code: Some(error.code).filter(|code| !code.is_empty()),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    server: &str,
    args: Value,
) -> ToolResult {
    scope.resolved_caller()?;
    if !args.is_object() {
        return Err("Expected tool arguments object".into());
    }
    Ok(match run(ctx, scope, name, server, args).await {
        Ok(mut result) => {
            result["serverId"] = json!(server);
            ToolOutput::structured(result)
        }
        Err(Failure { message, code }) => {
            let mut failure = json!({"serverId":server,"error":message});
            if let Some(code) = code {
                failure["code"] = json!(code);
            }
            ToolOutput {
                content: vec![json!({"type":"text","text":failure.to_string()})],
                structured_content: failure,
                is_error: true,
            }
        }
    })
}

async fn run(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    server: &str,
    args: Value,
) -> Result<Value, Failure> {
    let permissions = match scope {
        ToolScope::Granted(permissions) => permissions,
        _ => &DaemonPermission::ALL[..],
    };
    let mut host = ctx.hosts().open_session(server, permissions).await?;
    let host = &mut host;
    match name {
        "create_agent" => {
            Box::pin(agent_messaging::create_remote(
                ctx, scope, server, host, args,
            ))
            .await
        }
        "send_agent_prompt" => {
            Box::pin(agent_messaging::send_remote(ctx, scope, server, host, args)).await
        }
        "get_agent_status" => {
            let agent = target(host, &args).await?;
            Ok(json!({"status":agent["status"],"snapshot":agent}))
        }
        "get_agent_activity" => {
            let agent = target(host, &args).await?;
            let limit = workspaces::optional::<f64>(&args, "limit")?.unwrap_or_default() as usize;
            let mut page = host
                .request(json!({
                    "type":"fetch_agent_timeline_request","agentId":agent["id"],
                    "direction":"tail","limit":limit
                }))
                .await?;
            refused(&page)?;
            let items = match page["entries"].take() {
                Value::Array(entries) => entries,
                _ => Vec::new(),
            };
            let items = items.into_iter().map(|mut entry| entry["item"].take());
            let (count, content) = summarize_activity(items.collect(), limit);
            Ok(json!({
                "agentId":agent["id"],"updateCount":count,"currentModeId":agent["currentModeId"],
                "content":content
            }))
        }
        "list_agents" => {
            let keys = [
                "query",
                "workspaceId",
                "cwd",
                "labels",
                "statuses",
                "includeArchived",
                "includeBackground",
            ];
            let mut request = list(host, &args, &keys)?;
            request["type"] = json!("fetch_agents_request");
            if !host.supports("discoveryQuery") {
                let cwd = take_cwd(&mut request)?;
                let mut wanted = request.clone();
                wanted["requestId"] = json!("");
                let mut entries: Vec<AgentDirectoryResponseEntry> =
                    parse(&all(host, request, &["query", "workspaceId"]).await?)?;
                entries.retain(|entry| is_within(&entry.agent.cwd, cwd.as_deref()));
                let agents = select_agents(entries, &parse(&wanted)?);
                return Ok(first(&wanted, "agents", agents, agents::discovery));
            }
            request["order"] = json!("attention");
            let page = host.request(request).await?;
            let agents: Vec<Value> = entries(&page)
                .map(|entry| parse(&entry["agent"]).map(|a: AgentSnapshot| agents::discovery(a)))
                .collect::<Result<_, _>>()?;
            Ok(json!({
                "totalCount":total(&page, agents.len()),"hasMore":page["pageInfo"]["hasMore"],
                "agents":agents
            }))
        }
        "list_workspaces" => {
            let keys = ["query", "projectId", "cwd", "includeBackground"];
            let mut request = list(host, &args, &keys)?;
            request["type"] = json!("fetch_workspaces_request");
            if !host.supports("discoveryQuery") {
                let cwd = take_cwd(&mut request)?;
                let wanted = request.clone();
                // The whole ID of a background workspace finds it too.
                if wanted["filter"].get("query").is_some() && host.supports("backgroundWorkspaces")
                {
                    request["filter"]["includeBackground"] = json!(true);
                }
                let mut rows: Vec<WorkspaceDescriptor> =
                    parse(&all(host, request, &["query"]).await?)?;
                rows.retain(|row| is_within(&row.workspace_directory, cwd.as_deref()));
                let rows = select_workspaces(rows, &parse(&wanted["filter"])?);
                return Ok(first(&wanted, "workspaces", rows, |row| {
                    workspaces::discovery(&row)
                }));
            }
            let page = host.request(request).await?;
            let rows: Vec<Value> = entries(&page)
                .map(|entry| parse(entry).map(|row| workspaces::discovery(&row)))
                .collect::<Result<_, _>>()?;
            Ok(json!({
                "totalCount":total(&page, rows.len()),"hasMore":page["pageInfo"]["hasMore"],
                "workspaces":rows
            }))
        }
        "inspect_workspace" => {
            let id = workspace_id(&args)?;
            let row = if host.supports("discoveryQuery") {
                let mut answer = host
                    .request(json!({"type":"fetch_workspace_request","workspaceId":id}))
                    .await?;
                refused(&answer)?;
                Some(answer["workspace"].take())
                    .filter(|row| !row.is_null())
                    .map(|row| parse(&row))
                    .transpose()?
            } else {
                find_workspace(host, id).await?
            };
            let row = row.ok_or_else(|| format!("Workspace {id} not found"))?;
            Ok(workspaces::inspect(&row))
        }
        "create_workspace" => create_workspace(ctx, scope, host, args).await,
        "update_workspace" => update_workspace(host, args).await,
        _ => Err(format!("{name} cannot run on another host").into()),
    }
}

pub(super) fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, Failure> {
    T::deserialize(value).map_err(|e| format!("Cannot read the host's answer: {e}").into())
}

/// The error an answer carries instead of a result.
pub(super) fn refused(answer: &Value) -> Result<(), Failure> {
    match answer["error"].as_str() {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

/// The agent an ID or a unique prefix of it names on the host.
pub(super) async fn target(host: &mut HostClient, args: &Value) -> Result<Value, Failure> {
    let id = nonempty(args, "agentId")?.ok_or("agentId is required")?;
    let agent = fetch_agent(host, id).await?;
    agent.ok_or_else(|| format!("Agent {id} not found").into())
}

async fn fetch_agent(host: &mut HostClient, id: &str) -> Result<Option<Value>, Failure> {
    let mut answer = host
        .request(json!({"type":"fetch_agent_request","agentId":id}))
        .await?;
    refused(&answer)?;
    Ok(Some(answer["agent"].take()).filter(|agent| !agent.is_null()))
}

pub(super) async fn find_workspace(
    host: &mut HostClient,
    id: &str,
) -> Result<Option<WorkspaceDescriptor>, Failure> {
    let mut filter = json!({"query":id});
    if host.supports("backgroundWorkspaces") {
        filter["includeBackground"] = json!(true);
    }
    let request = json!({"type":"fetch_workspaces_request","filter":filter});
    let rows = all(host, request, &[]).await?;
    let row = rows.as_array().into_iter().flatten();
    row.into_iter()
        .find(|row| row["id"] == id)
        .map(parse)
        .transpose()
}

/// Every entry of a list. Leaves out the filters in `without`.
async fn all(
    host: &mut HostClient,
    mut request: Value,
    without: &[&str],
) -> Result<Value, Failure> {
    if let Some(filter) = request["filter"].as_object_mut() {
        filter.retain(|key, _| !without.contains(&key.as_str()));
    }
    request["page"] = json!({"limit":200});
    let mut found = Vec::new();
    loop {
        let mut answer = host.request(request.clone()).await?;
        if let Value::Array(entries) = answer["entries"].take() {
            found.extend(entries);
        }
        let Some(cursor) = answer["pageInfo"]["nextCursor"].as_str() else {
            return Ok(found.into());
        };
        request["page"]["cursor"] = json!(cursor);
    }
}

/// The first rows of a list this daemon filtered itself.
fn first<T>(wanted: &Value, name: &str, rows: Vec<T>, show: impl Fn(T) -> Value) -> Value {
    let limit = wanted["page"]["limit"].as_u64().unwrap_or_default() as usize;
    let count = rows.len();
    let rows: Vec<Value> = rows.into_iter().take(limit).map(show).collect();
    json!({"totalCount":count,"hasMore":count > limit,name:rows})
}

fn take_cwd(request: &mut Value) -> Result<Option<String>, Failure> {
    let filter = request["filter"].as_object_mut();
    let Some(Value::String(cwd)) = filter.and_then(|filter| filter.remove("cwd")) else {
        return Ok(None);
    };
    let cwd = cwd.trim();
    if !cwd.starts_with('/') && !is_windows(cwd) {
        return Err("Home-relative or relative cwd filters require an updated Paseo host. Pass an absolute path on the target host.".into());
    }
    Ok(Some(cwd.to_owned()))
}

fn is_windows(path: &str) -> bool {
    path.starts_with(r"\\") || matches!(path.as_bytes(), [_, b':', b'/' | b'\\', ..])
}

/// Whether a path is in a directory. Both are of another host, so only their text counts.
fn is_within(path: &str, directory: Option<&str>) -> bool {
    directory.is_none_or(|directory| segments(path).starts_with(&segments(directory)))
}

fn segments(path: &str) -> Vec<String> {
    let path = path.trim();
    let windows = is_windows(path);
    let mut segments = Vec::new();
    for segment in path.split(|c| c == '/' || (windows && c == '\\')) {
        match segment {
            "" | "." => {}
            ".." => drop(segments.pop()),
            _ if windows => segments.push(segment.to_lowercase()),
            _ => segments.push(segment.to_owned()),
        }
    }
    segments
}

fn entries(page: &Value) -> impl Iterator<Item = &Value> {
    page["entries"].as_array().into_iter().flatten()
}

fn total(page: &Value, shown: usize) -> Value {
    let total = &page["pageInfo"]["totalCount"];
    total.as_u64().map_or(json!(shown), |total| json!(total))
}

/// The filter and page of a list, from the arguments in `keys`.
fn list(host: &HostClient, args: &Value, keys: &[&str]) -> Result<Value, Failure> {
    let limit = workspaces::optional::<u64>(args, "limit")?.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("limit must be between 1 and 100".into());
    }
    let mut filter = Map::new();
    for key in keys {
        let Some(value) = args.get(*key) else {
            continue;
        };
        if matches!(*key, "query" | "workspaceId" | "cwd")
            && value.as_str().is_some_and(|value| value.trim().is_empty())
        {
            continue;
        }
        if *key != "includeBackground" || value == true {
            filter.insert((*key).to_owned(), value.clone());
        }
    }
    if filter.contains_key("includeBackground") {
        needs(host, "backgroundWorkspaces", "list background work")?;
    }
    Ok(json!({"filter":filter,"page":{"limit":limit}}))
}

pub(super) fn needs(host: &HostClient, feature: &str, what: &str) -> Result<(), Failure> {
    if host.supports(feature) {
        return Ok(());
    }
    Err(format!("Update the Paseo host to {what}.").into())
}

fn workspace_id(args: &Value) -> Result<&str, Failure> {
    let id = args.get("workspaceId").and_then(Value::as_str);
    id.map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "workspaceId is required when targeting a remote host".into())
}

async fn create_workspace(
    ctx: &ToolContext,
    scope: &ToolScope,
    host: &mut HostClient,
    args: Value,
) -> Result<Value, Failure> {
    let source = workspace_source(&args)?;
    if source["kind"] == "managed_directory" {
        needs(
            host,
            PROJECTLESS_WORKSPACES_FEATURE,
            "create workspaces without a project",
        )?;
    }
    let mut request = json!({"type":"workspace.create.request","source":source});
    if let Some(title) = nonempty(&args, "title")? {
        request["title"] = json!(title);
    }
    if let Some(mut metadata) = workspaces::optional::<Map<String, Value>>(&args, "metadata")? {
        needs(host, "entityMetadata", "store workspace metadata")?;
        metadata.retain(|_, value| !value.is_null());
        request["metadata"] = json!(metadata);
    }
    let background = match workspaces::optional::<bool>(&args, "background")? {
        Some(background) => Some(background),
        None => agent_messaging::caller_snapshot(ctx, scope)
            .await?
            .and_then(|caller| caller.background)
            .filter(|background| *background),
    };
    if let Some(background) = background {
        needs(host, "backgroundWorkspaces", "create background workspaces")?;
        request["background"] = json!(background);
    }
    let answer = host.request_unbounded(request).await?;
    refused(&answer)?;
    if answer["workspace"].is_null() {
        return Err("Workspace creation failed".into());
    }
    Ok(workspaces::summary(&parse(&answer["workspace"])?))
}

fn workspace_source(args: &Value) -> Result<Value, Failure> {
    let isolation = args["isolation"].as_str().unwrap_or_default();
    if isolation == "managed" {
        for key in ["path", "projectId"] {
            if args.get(key).is_some() {
                return Err(format!("{key} cannot be set when isolation is managed").into());
            }
        }
        if workspaces::WORKTREE_OPTIONS
            .iter()
            .any(|key| args.get(*key).is_some())
        {
            return Err("Worktree options require isolation worktree".into());
        }
        return Ok(json!({"kind":"managed_directory"}));
    }
    if !matches!(isolation, "local" | "worktree") {
        return Err("isolation must be local, worktree or managed".into());
    }
    let path = nonempty(args, "path")?.ok_or("path is required when targeting a remote host")?;
    let mut source = json!({"kind":"directory","path":path});
    let mut copies = vec![("projectId", "projectId")];
    if isolation == "worktree" {
        let mode = nonempty(args, "mode")?;
        let pull_request = args.get("prNumber").is_some();
        if mode == Some("branch-off") && pull_request {
            return Err("branch, prNumber, and forge require a checkout mode".into());
        }
        let branch_off = mode == Some("branch-off") || (mode.is_none() && !pull_request);
        let action = if branch_off { "branch-off" } else { "checkout" };
        source = json!({"kind":"worktree","cwd":path,"action":action});
        copies.extend([
            ("baseBranch", "baseBranch"),
            ("branchName", "branchName"),
            ("branch", "refName"),
            ("prNumber", "githubPrNumber"),
            ("worktreeSlug", "worktreeSlug"),
        ]);
    }
    for (from, to) in copies {
        if let Some(value) = args.get(from) {
            source[to] = value.clone();
        }
    }
    Ok(source)
}

async fn update_workspace(host: &mut HostClient, args: Value) -> Result<Value, Failure> {
    let id = workspace_id(&args)?;
    let (title, metadata) = (args.get("title"), args.get("metadata"));
    if title.is_none() && metadata.is_none() {
        return Err("Specify at least one field to update: title or metadata".into());
    }
    // A host that has no metadata fails before anything changed.
    if let Some(patch) = metadata {
        needs(host, "entityMetadata", "store workspace metadata")?;
        let answer = host
            .request(json!({
                "type":"workspace.metadata.update.request","workspaceId":id,"patch":patch
            }))
            .await?;
        accepted(&answer, "The host did not store the metadata")?;
    }
    if let Some(title) = title {
        if !title.is_null() {
            nonempty(&args, "title")?;
        }
        let answer = host
            .request(json!({
                "type":"workspace.title.set.request","workspaceId":id,"title":title
            }))
            .await?;
        accepted(&answer, "The host did not set the title")?;
    }
    let row = find_workspace(host, id).await?;
    let row = row.ok_or_else(|| format!("Workspace {id} not found"))?;
    Ok(workspaces::summary(&row))
}

pub(super) fn accepted(answer: &Value, otherwise: &str) -> Result<(), Failure> {
    if answer["accepted"] == true {
        return Ok(());
    }
    refused(answer)?;
    Err(otherwise.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_another_host_compare_by_their_text() {
        for (path, directory, within) in [
            ("/srv/app/web", "/srv/app/", true),
            ("/srv/app", "/srv/./lib/../app", true),
            ("/srv/apple", "/srv/app", false),
            ("/srv/App", "/srv/app", false),
            (r"C:\Work\App\web", "c:/work/app", true),
            (r"D:\Work", r"C:\Work", false),
        ] {
            assert_eq!(
                is_within(path, Some(directory)),
                within,
                "{path} {directory}"
            );
        }
        assert!(is_within("/srv", None));
        let mut request = json!({"filter":{"cwd":"~/app"}});
        assert!(take_cwd(&mut request).is_err());
    }

    #[test]
    fn a_list_of_an_older_host_is_filtered_and_ranked_here() {
        let row = |id: &str, name: &str, day: u8, background: bool| {
            json!({
                "id":id,"projectId":"p","projectDisplayName":"Shop","projectRootPath":"/shop",
                "workspaceDirectory":"/shop","projectKind":"git","workspaceKind":"directory",
                "name":name,"status":"done","activityAt":null,"scripts":[],
                "background":background,"updatedAt":format!("2026-12-0{day}T00:00:00.000Z")
            })
        };
        let rows = json!([
            row("w1", "relabel", 9, false),
            row("w2", "Label", 1, false),
            row("w3", "Label", 2, false),
            row("w4", "Label", 3, true),
        ]);
        let ids = |filter: Value| -> Vec<String> {
            let rows = parse(&rows).unwrap_or_else(|error| panic!("{}", error.message));
            let filter = serde_json::from_value(filter).unwrap();
            let rows = select_workspaces(rows, &filter);
            rows.into_iter().map(|row| row.id).collect()
        };
        assert_eq!(ids(json!({"query":"label"})), ["w3", "w2", "w1"]);
        assert_eq!(ids(json!({"query":"w4"})), ["w4"]);
        assert_eq!(ids(json!({})), ["w1", "w3", "w2"]);

        let entry = |id: &str, status: &str, day: u8, workspace: &str| {
            json!({"project":null,"agent":{
                "id":id,"provider":"claude","cwd":"/shop","model":"opus","title":"Label",
                "createdAt":"2026-12-01T00:00:00.000Z","lastUserMessageAt":null,
                "updatedAt":format!("2026-12-0{day}T00:00:00.000Z"),"status":status,
                "capabilities":{
                    "supportsStreaming":true,"supportsSessionPersistence":true,
                    "supportsDynamicModes":true,"supportsMcpServers":true,
                    "supportsReasoningStream":true,"supportsToolInvocations":true
                },
                "currentModeId":null,"availableModes":[],"pendingPermissions":[],
                "persistence":null,"labels":{},"workspaceId":workspace
            }})
        };
        let entries = json!([
            entry("a1", "idle", 3, "w1"),
            entry("a2", "running", 2, "w1"),
            entry("a3", "running", 4, "w2"),
        ]);
        let list = |filter: Value| {
            let request = json!({
                "type":"fetch_agents_request","requestId":"","filter":filter,"page":{"limit":1}
            });
            let read = |error: Failure| -> Value { panic!("{}", error.message) };
            let (Ok(entries), Ok(wanted)) = (parse(&entries), parse(&request)) else {
                return read("unreadable".into());
            };
            let agents = select_agents(entries, &wanted);
            first(&request, "agents", agents, |agent| json!(agent.id))
        };
        let answer = list(json!({"workspaceId":"w1"}));
        assert_eq!(
            answer,
            json!({"totalCount":2,"hasMore":true,"agents":["a2"]})
        );
        let answer = list(json!({"workspaceId":"w1","query":"label"}));
        assert_eq!(answer["agents"], json!(["a1"]));
        assert_eq!(list(json!({"query":"a3"}))["totalCount"], 1);
    }
}
