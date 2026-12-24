//! What a session may reach (upstream `session-scope` and `session-scope-guard`).
//!
//! The checks read messages as JSON: hundreds of kinds name the same few things.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use paseo_core::agent_storage::AgentStorage;
use paseo_core::paths::{
    get_relative_path_inside_root, normalize_path_for_identity, resolve_path_string,
};
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    DaemonPermission, DirectorySuggestionsResponsePayload, SessionInboundMessage, SessionScope,
};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::grant::event_permissions;
use crate::services::DaemonServices;
use crate::services::plugin::Limits;

/// How long an agent known to be in scope is not looked up again. Its stream names it a lot.
const REMEMBER: Duration = Duration::from_secs(5);

/// Reach the same in every scope: nothing here belongs to a project, or the reply is filtered.
const UNLIMITED: &[&str] = &[
    "browser.automation.execute.response",
    "browser.host.register.request",
    "client_heartbeat",
    "creation.subscribe.request",
    "diagnostics.request",
    "diff.unsubscribe.request",
    "fetch_agent_history_request",
    "fetch_agents_request",
    "fetch_workspaces_request",
    "fs.file.unsubscribe.request",
    "get_daemon_config_request",
    "get_providers_snapshot_request",
    "list_available_providers_request",
    "list_commands_request",
    "list_provider_features_request",
    "list_provider_models_request",
    "list_provider_modes_request",
    "ping",
    "project.list.request",
    "project.suggestions.request",
    "provider_diagnostic_request",
    "push.unregister.request",
    "refresh_providers_snapshot_request",
    "register_push_token",
    "restart_server_request",
    "schedule/list",
    "session.events.set_subscription.request",
    "set_daemon_config_request",
    "shutdown_server_request",
    "subscription.release.request",
    "unsubscribe_checkout_diff_request",
    "unsubscribe_terminal_request",
    "workspace.archive.list.request",
    "workspace.github.search_repositories.request",
    "workspace.label.delete.inspect.request",
    "workspace.label.delete.request",
    "workspace.label.list.request",
    "workspace.label.update.request",
];
const UNLIMITED_FAMILIES: &[&str] = &[
    "access.",
    "agent.skills.",
    "chat/",
    "daemon.",
    "hosts.",
    "loop/",
    "mcp_server.",
    "network.tunnel.",
    "plugin.",
    "provider.",
    "tunnel.",
    "usage.",
];
/// May name no place at all. The reply is filtered then.
const ANYWHERE: &[&str] = &[
    "directory_suggestions_request",
    "fetch_recent_provider_sessions_request",
    "list_terminals_request",
    "paseo_worktree_list_request",
    "subscribe_terminals_request",
    "unsubscribe_terminals_request",
];

pub(crate) fn normalize_path(path: &str) -> String {
    normalize_path_for_identity(&resolve_path_string(&expand_tilde(path)))
}

/// Both are normalized.
fn inside(root: &str, path: &str) -> bool {
    root == "/" || get_relative_path_inside_root(root, path).is_some()
}

fn outermost(mut prefixes: Vec<String>) -> Vec<String> {
    prefixes.sort_unstable();
    let mut kept: Vec<String> = Vec::new();
    for prefix in prefixes {
        if !kept.iter().any(|root| inside(root, &prefix)) {
            kept.push(prefix);
        }
    }
    kept
}

fn unique(mut ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

/// Resolves the paths once, so later checks only compare them.
pub(crate) fn normalize(scope: SessionScope) -> SessionScope {
    let prefixes = |own: Vec<String>| outermost(own.iter().map(|p| normalize_path(p)).collect());
    SessionScope {
        project_ids: scope.project_ids.map(unique),
        workspace_ids: scope.workspace_ids.map(unique),
        path_prefixes: scope.path_prefixes.map(prefixes),
    }
}

/// What both normalized scopes reach.
pub(crate) fn intersect(own: SessionScope, next: SessionScope) -> SessionScope {
    fn both(
        own: Option<Vec<String>>,
        next: Option<Vec<String>>,
        common: impl FnOnce(Vec<String>, Vec<String>) -> Vec<String>,
    ) -> Option<Vec<String>> {
        match (own, next) {
            (Some(own), Some(next)) => Some(common(own, next)),
            (own, next) => own.or(next),
        }
    }
    fn ids(mut own: Vec<String>, next: Vec<String>) -> Vec<String> {
        own.retain(|id| next.contains(id));
        own
    }
    let paths = |own: Vec<String>, next: Vec<String>| {
        let mut common = Vec::new();
        for a in &own {
            for b in &next {
                if inside(a, b) {
                    common.push(b.clone());
                } else if inside(b, a) {
                    common.push(a.clone());
                }
            }
        }
        outermost(common)
    };
    SessionScope {
        project_ids: both(own.project_ids, next.project_ids, ids),
        workspace_ids: both(own.workspace_ids, next.workspace_ids, ids),
        path_prefixes: both(own.path_prefixes, next.path_prefixes, paths),
    }
}

struct Project {
    id: String,
    root: String,
}

struct Workspace {
    id: String,
    project_id: Option<String>,
    cwd: String,
    archived: bool,
}

/// Where something runs.
#[derive(Default)]
struct Place<'a> {
    workspace_id: Option<&'a str>,
    project_id: Option<&'a str>,
    cwd: Option<&'a str>,
}

/// A scope, and the projects and workspaces it is about.
struct Reach {
    scope: SessionScope,
    projects: Vec<Project>,
    workspaces: Vec<Workspace>,
}

fn listed(ids: &Option<Vec<String>>, id: Option<&str>) -> bool {
    ids.as_ref()
        .is_none_or(|ids| id.is_some_and(|id| ids.iter().any(|own| own == id)))
}

impl Reach {
    /// The workspace with the deepest directory around `path`, which is normalized. Of several in
    /// one directory, one that the scope reaches.
    fn workspace_around(&self, path: &str) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .map(|own| (normalize_path(&own.cwd), own))
            .filter(|(root, _)| inside(root, path))
            .max_by_key(|(root, own)| (root.len(), self.workspace(own)))
            .map(|(_, own)| own)
    }

    fn project_around(&self, path: &str) -> Option<&Project> {
        self.projects
            .iter()
            .map(|own| (normalize_path(&own.root), own))
            .filter(|(root, _)| inside(root, path))
            .max_by_key(|(root, _)| root.len())
            .map(|(_, own)| own)
    }

    fn names_ids(&self) -> bool {
        self.scope.project_ids.is_some() || self.scope.workspace_ids.is_some()
    }

    fn prefix(&self, path: &str) -> bool {
        self.scope.path_prefixes.as_ref().is_none_or(|prefixes| {
            let path = normalize_path(path);
            prefixes.iter().any(|root| inside(root, &path))
        })
    }

    fn place(&self, place: &Place<'_>) -> bool {
        listed(&self.scope.workspace_ids, place.workspace_id)
            && listed(&self.scope.project_ids, place.project_id)
            && (self.scope.path_prefixes.is_none() || place.cwd.is_some_and(|cwd| self.prefix(cwd)))
    }

    fn workspace(&self, workspace: &Workspace) -> bool {
        self.place(&Place {
            workspace_id: Some(&workspace.id),
            project_id: workspace.project_id.as_deref(),
            cwd: Some(&workspace.cwd),
        })
    }

    fn known_workspace(&self, id: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|own| own.id == id)
    }

    fn workspace_id(&self, id: &str) -> bool {
        self.known_workspace(id)
            .is_some_and(|workspace| self.workspace(workspace))
    }

    /// A scope of workspaces reaches the projects that hold one of them.
    fn project(&self, id: &str, root: &str) -> bool {
        listed(&self.scope.project_ids, Some(id))
            && self.prefix(root)
            && (self.scope.workspace_ids.is_none()
                || self
                    .workspaces
                    .iter()
                    .any(|own| own.project_id.as_deref() == Some(id) && self.workspace(own)))
    }

    fn project_id(&self, id: &str) -> bool {
        self.projects
            .iter()
            .any(|own| own.id == id && self.project(id, &own.root))
    }

    /// A place that may leave out its project.
    fn location(&self, workspace_id: Option<&str>, cwd: Option<&str>) -> bool {
        let project_id = if self.scope.project_ids.is_none() {
            None
        } else if let Some(own) = workspace_id.and_then(|id| self.known_workspace(id)) {
            own.project_id.as_deref()
        } else {
            cwd.map(normalize_path).and_then(|cwd| {
                self.workspace_around(&cwd)
                    .and_then(|own| own.project_id.as_deref())
                    .or_else(|| self.project_around(&cwd).map(|own| own.id.as_str()))
            })
        };
        self.place(&Place {
            workspace_id,
            project_id,
            cwd,
        })
    }

    fn path(&self, path: &str) -> bool {
        if !self.prefix(path) {
            return false;
        }
        if !self.names_ids() {
            return true;
        }
        let path = normalize_path(path);
        match self.workspace_around(&path) {
            Some(workspace) => self.workspace(workspace),
            None => self
                .project_around(&path)
                .is_some_and(|project| self.project(&project.id, &project.root)),
        }
    }

    /// `path` in the directory `cwd`. Links and `..` do not lead out of the scope.
    fn file(&self, cwd: &str, path: Option<&str>) -> bool {
        if !self.path(cwd) {
            return false;
        }
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            return true;
        };
        let file = Path::new(&expand_tilde(cwd)).join(path);
        let file = file.to_string_lossy();
        if !self.prefix(&file) {
            return false;
        }
        if !self.names_ids() {
            return true;
        }
        let file = normalize_path(&file);
        if let Some(workspace) = self.workspace_around(&file) {
            return self.workspace(workspace);
        }
        // Nothing holds the file. A directory of a workspace does not reach outside of it.
        self.workspace_around(&normalize_path(cwd)).is_none() && self.path(&file)
    }
}

/// The scope of a session, and the daemon to look things up in. Blocks.
struct Lookup {
    services: Arc<DaemonServices>,
    reach: Reach,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

impl Lookup {
    fn new(services: Arc<DaemonServices>, scope: SessionScope) -> Self {
        let (projects, workspaces) = services.workspace.places().unwrap_or_else(|error| {
            // Then the scope reaches nothing by ID.
            tracing::warn!(%error, "Could not read what a session scope reaches");
            Default::default()
        });
        let projects = projects.into_iter().map(|own| Project {
            id: own.project_id,
            root: own.root_path,
        });
        let workspaces = workspaces.into_iter().map(|own| Workspace {
            id: own.workspace_id,
            project_id: own.project_id,
            cwd: own.cwd,
            archived: own.archived_at.as_option().is_some(),
        });
        Self {
            services,
            reach: Reach {
                scope,
                projects: projects.collect(),
                workspaces: workspaces.collect(),
            },
        }
    }

    fn agents(&self) -> AgentStorage {
        self.services.workspace.update_publisher().agent_storage()
    }

    fn agent(&self, id: &str) -> bool {
        let agent = self.agents().get(id).ok().flatten();
        agent.is_some_and(|own| {
            self.reach
                .location(own.workspace_id.as_deref(), Some(&own.cwd))
        })
    }

    /// `entry` is a terminal as the client sees it.
    fn terminal(&self, id: &str, entry: Option<(&Value, Option<&str>)>) -> bool {
        let known = self.services.workspace.terminals().get(id);
        match (known, entry) {
            (Some(own), _) => self.reach.location(Some(&own.workspace_id), Some(&own.cwd)),
            (None, Some((entry, workspace))) => self.reach.location(workspace, text(entry, "cwd")),
            (None, None) => false,
        }
    }

    fn schedule_target(&self, target: &Value) -> bool {
        if target["type"] == "new-agent" {
            text(&target["config"], "cwd").is_some_and(|cwd| self.reach.path(cwd))
        } else {
            text(target, "agentId").is_some_and(|id| self.agent(id))
        }
    }

    fn schedule(&self, message: &Value) -> Result<(), String> {
        let outside = || Err("Schedule target is outside session scope".to_owned());
        if message["type"] == "schedule/create" {
            if self.schedule_target(&message["target"]) {
                return Ok(());
            }
            return outside();
        }
        let id = text(message, "scheduleId").unwrap_or_default();
        let schedule = self.services.schedule.inspect(id.to_owned());
        let known = tokio::runtime::Handle::current().block_on(schedule);
        if !known.is_ok_and(|schedule| self.schedule_target(&json!(schedule.target))) {
            return Err(format!("Schedule {id} is outside session scope"));
        }
        match text(&message["newAgentConfig"], "cwd") {
            Some(cwd) if !self.reach.path(cwd) => outside(),
            _ => Ok(()),
        }
    }

    /// Everything the message names must be in scope. `required` refuses one that names nothing.
    fn places(&self, message: &Value, required: bool) -> Result<(), String> {
        type Check = fn(&Lookup, &str) -> bool;
        const FIELDS: &[(&str, &str, Check)] = &[
            ("projectId", "Project", |own, id| own.reach.project_id(id)),
            ("workspaceId", "Workspace", |own, id| {
                own.reach.workspace_id(id)
            }),
            ("workspaceIds", "Workspace", |own, id| {
                own.reach.workspace_id(id)
            }),
            ("terminalId", "Terminal", |own, id| own.terminal(id, None)),
            ("terminalIds", "Terminal", |own, id| own.terminal(id, None)),
            ("agentId", "Agent", Lookup::agent),
            ("agentIds", "Agent", Lookup::agent),
            ("parentAgentId", "Agent", Lookup::agent),
            ("callerAgentId", "Agent", Lookup::agent),
            ("cwd", "Path", |own, path| own.reach.path(path)),
            ("repoRoot", "Path", |own, path| own.reach.path(path)),
            ("worktreePath", "Path", |own, path| own.reach.path(path)),
        ];
        let mut named = false;
        for (field, label, check) in FIELDS {
            let value = &message[field];
            named |= value.is_array();
            let one = std::slice::from_ref(value);
            for name in value.as_array().map_or(one, Vec::as_slice) {
                let Some(name) = name.as_str().filter(|name| !name.is_empty()) else {
                    continue;
                };
                named = true;
                if !check(self, name) {
                    return Err(format!("{label} {name} is outside session scope"));
                }
            }
        }
        if let Some(path) = text(message, "filePath")
            && Path::new(path).is_absolute()
            && !self.reach.path(path)
        {
            return Err(format!("Path {path} is outside session scope"));
        }
        if required && !named {
            return Err("Target is outside session scope".to_owned());
        }
        Ok(())
    }

    fn inbound(&self, message: &Value) -> Result<(), String> {
        let kind = message["type"].as_str().unwrap_or_default();
        let files = |allowed: bool| {
            allowed
                .then_some(())
                .ok_or_else(|| "Filesystem path is outside session scope".to_owned())
        };
        let cwd = || text(message, "cwd").unwrap_or_default();
        match kind {
            "file.upload.request" => {
                Err("Operation is not allowed under a scoped session".to_owned())
            }
            "agent.queue.sync.request" => self.places(&message["args"], true),
            "create_agent_request" | "agent.create.request" => {
                let mut target = json!({"cwd": message["config"]["cwd"]});
                for field in ["workspaceId", "callerAgentId"] {
                    target[field] = message[field].clone();
                }
                self.places(&target, true)
            }
            "resume_agent_request" => {
                let outside = "Agent persistence handle is outside session scope";
                if let Some(cwd) = text(&message["overrides"], "cwd")
                    && !self.reach.path(cwd)
                {
                    return Err(format!("Path {cwd} is outside session scope"));
                }
                let handle = &message["handle"];
                let provider = text(handle, "provider").unwrap_or_default();
                let agents = self.agents();
                let mut known = Vec::new();
                for field in ["sessionId", "nativeHandle"] {
                    if let Some(id) = text(handle, field) {
                        let found = agents.list_by_provider_session(provider, id);
                        known.extend(found.map_err(|error| error.to_string())?);
                    }
                }
                let reached = !known.is_empty()
                    && known.iter().all(|own| {
                        self.reach
                            .location(own.workspace_id.as_deref(), Some(&own.cwd))
                    });
                reached.then_some(()).ok_or_else(|| outside.to_owned())
            }
            "file_explorer_request"
            | "file_download_token_request"
            | "fs.entry.delete.request"
            | "fs.entry.duplicate.request"
            | "fs.file.subscribe.request"
            | "fs.file.write.request" => files(self.reach.file(cwd(), text(message, "path"))),
            "fs.entry.create.request" => {
                let parent = Path::new(message["parentPath"].as_str().unwrap_or_default());
                let path = parent.join(message["name"].as_str().unwrap_or_default());
                files(self.reach.file(cwd(), Some(&path.to_string_lossy())))
            }
            "fs.entry.rename.request" => {
                let path = message["path"].as_str().unwrap_or_default();
                let parent = Path::new(path).parent().unwrap_or(Path::new(""));
                let next = parent.join(message["name"].as_str().unwrap_or_default());
                files(
                    self.reach.file(cwd(), Some(path))
                        && self.reach.file(cwd(), Some(&next.to_string_lossy())),
                )
            }
            "project.create_directory.request" => {
                let parent = text(message, "parentPath").unwrap_or_default();
                files(self.reach.file(parent, text(message, "name")))
            }
            "project.github.clone.request" => {
                let target = text(message, "targetDirectory").unwrap_or_default();
                files(self.reach.path(target))
            }
            "project.remove.request" => {
                self.places(message, true)?;
                let id = message["projectId"].as_str();
                let mut own = self.reach.workspaces.iter();
                // Removing it would remove what the session does not reach.
                match own.find(|own| {
                    !own.archived && own.project_id.as_deref() == id && !self.reach.workspace(own)
                }) {
                    Some(own) => Err(format!("Workspace {} is outside session scope", own.id)),
                    None => Ok(()),
                }
            }
            "workspace.create.request" => {
                let source = &message["source"];
                if source["kind"] == "managed_directory" {
                    return Err(
                        "Managed directory workspace creation is not allowed under a \
                                scoped session"
                            .to_owned(),
                    );
                }
                let from = if source["kind"] == "directory" {
                    "path"
                } else {
                    "cwd"
                };
                self.places(&json!({"callerAgentId": message["callerAgentId"]}), false)?;
                let target = json!({"projectId": source["projectId"], "cwd": source[from]});
                self.places(&target, true)
            }
            _ if UNLIMITED.contains(&kind)
                || UNLIMITED_FAMILIES
                    .iter()
                    .any(|family| kind.starts_with(family)) =>
            {
                Ok(())
            }
            _ if kind.starts_with("schedule/") => self.schedule(message),
            _ => self.places(message, !ANYWHERE.contains(&kind)),
        }
    }

    /// A workspace or an agent that is being created.
    fn creation(&self, snapshot: &Value) -> bool {
        let (workspace, agent) = (&snapshot["workspace"], &snapshot["agent"]);
        if workspace.is_object() {
            self.described(workspace)
        } else if agent.is_object() {
            self.reach
                .location(text(agent, "workspaceId"), text(agent, "cwd"))
        } else if let Some(id) = text(snapshot, "workspaceId") {
            self.reach.workspace_id(id)
        } else {
            text(snapshot, "agentId").is_some_and(|id| self.agent(id))
        }
    }

    /// `workspace` is a descriptor.
    fn described(&self, workspace: &Value) -> bool {
        self.reach.place(&Place {
            workspace_id: text(workspace, "id"),
            project_id: text(workspace, "projectId"),
            cwd: text(workspace, "workspaceDirectory"),
        })
    }

    fn described_project(&self, project: &Value) -> bool {
        let id = text(project, "projectId").unwrap_or_default();
        let root = text(project, "projectRootPath").unwrap_or_default();
        self.reach.project(id, root)
    }

    /// Takes what the session does not reach out of the message. `false` drops all of it.
    fn outbound(&self, message: &mut Value) -> bool {
        let kind = message["type"].as_str().unwrap_or_default().to_owned();
        let payload = &mut message["payload"];
        let path =
            |value: &Value, key: &str| text(value, key).is_some_and(|path| self.reach.path(path));
        let agent = |value: &Value| {
            self.reach
                .location(text(value, "workspaceId"), text(value, "cwd"))
        };
        let upsert = payload["kind"] == "upsert";
        let mut keep = |list: &str, allows: &dyn Fn(&Value) -> bool| {
            if let Some(entries) = payload[list].as_array_mut() {
                entries.retain(allows);
            }
            true
        };
        match kind.as_str() {
            "fetch_agents_response" | "fetch_agent_history_response" => {
                keep("entries", &|entry| agent(&entry["agent"]))
            }
            "fetch_recent_provider_sessions_response" => {
                keep("entries", &|entry| path(entry, "cwd"))
            }
            "fetch_workspaces_response" => {
                keep("entries", &|entry| self.described(entry))
                    && keep("emptyProjects", &|entry| self.described_project(entry))
            }
            "project.list.response" => keep("projects", &|entry| self.described_project(entry)),
            "project.suggestions.response" => keep("suggestions", &|entry| path(entry, "rootPath")),
            "paseo_worktree_list_response" => {
                keep("worktrees", &|entry| path(entry, "worktreePath"))
            }
            "schedule/list/response" => {
                keep("schedules", &|entry| self.schedule_target(&entry["target"]))
            }
            "workspace.archive.list.response" => keep("workspaces", &|entry| {
                text(entry, "workspaceId").is_some_and(|id| self.reach.workspace_id(id))
            }),
            "list_terminals_response" => keep("terminals", &|entry| {
                text(entry, "id").is_some_and(|id| self.terminal(id, Some((entry, None))))
            }),
            "terminals_changed" => {
                let workspace = text(payload, "workspaceId").map(str::to_owned);
                if let Some(id) = &workspace
                    && !self.reach.workspace_id(id)
                {
                    return false;
                }
                if let Some(terminals) = payload["terminals"].as_array_mut() {
                    terminals.retain(|entry| {
                        let entry = (text(entry, "id"), Some((entry, workspace.as_deref())));
                        entry.0.is_some_and(|id| self.terminal(id, entry.1))
                    });
                }
                true
            }
            "agent_update" if upsert => agent(&payload["agent"]),
            "agent_status" => agent(&payload["info"]),
            "terminal_attention_required" => agent(payload),
            "agent.provider_subagents.update" => {
                let child = if upsert {
                    &payload["subagent"]
                } else {
                    &*payload
                };
                text(child, "parentAgentId").is_some_and(|id| self.agent(id))
            }
            "project.update" if upsert => self.described_project(&payload["project"]),
            "project.update" => {
                text(payload, "projectId").is_some_and(|id| self.reach.project_id(id))
            }
            "workspace_update" if upsert => self.described(&payload["workspace"]),
            "workspace_update" => text(payload, "id").is_some_and(|id| self.reach.workspace_id(id)),
            "script_status_update" | "workspace_setup_progress" => {
                text(payload, "workspaceId").is_some_and(|id| self.reach.workspace_id(id))
            }
            "checkout_diff_update" | "checkout_status_update" => path(payload, "cwd"),
            "fs.file.update" => {
                let version = &payload["version"];
                text(version, "cwd").is_some_and(|cwd| self.reach.file(cwd, text(version, "path")))
            }
            "agent.create.update" | "workspace.create.update" => self.creation(payload),
            "creation.subscribe.response" => {
                if payload["snapshot"].is_object() && !self.creation(&payload["snapshot"]) {
                    *message = json!({"type": "rpc_error", "payload": {
                        "requestId": payload["requestId"],
                        "requestType": "creation.subscribe.request",
                        "error": "Creation is outside session scope",
                        "code": "access_denied",
                    }});
                }
                true
            }
            _ => text(payload, "agentId").is_some_and(|id| self.agent(id)),
        }
    }
}

/// Whether a message tells about something that may be out of scope.
fn filtered(kind: &str) -> bool {
    matches!(
        kind,
        "agent.background_work.update"
            | "agent.create.update"
            | "agent.provider_subagents.update"
            | "agent.timeline.replacement"
            | "agent.timeline.rewind"
            | "agent_archived"
            | "agent_attention_required"
            | "agent_deleted"
            | "agent_permission_request"
            | "agent_permission_resolved"
            | "agent_status"
            | "agent_stream"
            | "agent_update"
            | "checkout_diff_update"
            | "checkout_status_update"
            | "creation.subscribe.response"
            | "fetch_agent_history_response"
            | "fetch_agents_response"
            | "fetch_recent_provider_sessions_response"
            | "fetch_workspaces_response"
            | "fs.file.update"
            | "list_terminals_response"
            | "paseo_worktree_list_response"
            | "project.list.response"
            | "project.suggestions.response"
            | "project.update"
            | "schedule/list/response"
            | "script_status_update"
            | "terminal_attention_required"
            | "terminals_changed"
            | "workspace.archive.list.response"
            | "workspace.create.update"
            | "workspace_setup_progress"
            | "workspace_update"
    )
}

struct Held {
    /// Every permission that the session ever had, and may have opened a subscription with.
    ever: Vec<DaemonPermission>,
    /// Those it has now, if any are gone.
    left: Option<Vec<DaemonPermission>>,
}

/// Holds a connection to the scope of its session, and to its permissions once it lost some.
pub(crate) struct Guard {
    // The services know the connection.
    services: Weak<DaemonServices>,
    limits: watch::Receiver<Limits>,
    held: RwLock<Held>,
    agents: Mutex<HashMap<String, Instant>>,
}

impl Guard {
    pub(crate) fn new(
        services: &Arc<DaemonServices>,
        limits: watch::Receiver<Limits>,
        permissions: Vec<DaemonPermission>,
    ) -> Self {
        let held = Held {
            ever: permissions,
            left: None,
        };
        Self {
            services: Arc::downgrade(services),
            limits,
            held: RwLock::new(held),
            agents: Mutex::default(),
        }
    }

    pub(crate) fn limits(&self) -> bool {
        self.limits.borrow().scope.is_some()
    }

    /// The session has these permissions now, or another scope.
    pub(crate) fn changed(&self, permissions: &[DaemonPermission]) {
        let mut held = self.held.write().expect("held permissions");
        let gone = held.ever.iter().any(|own| !permissions.contains(own));
        held.left = gone.then(|| permissions.to_vec());
        for permission in permissions {
            if !held.ever.contains(permission) {
                held.ever.push(*permission);
            }
        }
        self.agents.lock().expect("scope agents").clear();
    }

    /// Whether what goes out needs a look.
    pub(crate) fn filters(&self) -> bool {
        self.limits() || self.held.read().expect("held permissions").left.is_some()
    }

    fn may_hear(&self, kind: &str) -> bool {
        let held = self.held.read().expect("held permissions");
        held.left.as_ref().is_none_or(|left| {
            event_permissions(kind)
                .is_none_or(|needed| needed.iter().any(|permission| left.contains(permission)))
        })
    }

    /// Whether a request for a place is within the scope.
    pub(crate) async fn reaches(&self, request: Value) -> bool {
        !self.limits()
            || self
                .look(move |own| own.inbound(&request).is_ok())
                .await
                .unwrap_or_default()
    }

    /// `None` when the daemon stops.
    async fn look<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Lookup) -> T + Send + 'static,
    ) -> Option<T> {
        let services = self.services.upgrade()?;
        let scope = self.limits.borrow().scope.clone().unwrap_or_default();
        let looked = tokio::task::spawn_blocking(move || work(&Lookup::new(services, scope)));
        looked
            .await
            .inspect_err(|error| tracing::error!(%error, "Session scope check failed"))
            .ok()
    }

    pub(crate) async fn inbound(&self, message: &SessionInboundMessage) -> Result<(), String> {
        let message = serde_json::to_value(message).map_err(|error| error.to_string())?;
        self.look(move |own| own.inbound(&message))
            .await
            .unwrap_or_else(|| Err("Could not check the session scope".to_owned()))
    }

    /// The frame without what the session does not reach. `None` if nothing is left.
    pub(crate) async fn outbound(&self, frame: String) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct Frame<'a> {
            #[serde(borrow)]
            message: Option<Message<'a>>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Message<'a> {
            #[serde(borrow, rename = "type")]
            kind: std::borrow::Cow<'a, str>,
            payload: Option<Named>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Named {
            agent_id: Option<Value>,
        }
        let streams = {
            let parsed: Frame<'_> = serde_json::from_str(&frame).ok()?;
            let Some(message) = parsed.message else {
                return Some(frame);
            };
            if !self.may_hear(&message.kind) {
                return None;
            }
            if !self.limits() || !filtered(&message.kind) {
                return Some(frame);
            }
            let agent = message.payload.and_then(|payload| payload.agent_id);
            agent
                .filter(|_| message.kind == "agent_stream")
                .and_then(|id| id.as_str().map(str::to_owned))
        };
        if let Some(id) = &streams
            && let Some(seen) = self.agents.lock().expect("scope agents").get(id)
            && seen.elapsed() < REMEMBER
        {
            return Some(frame);
        }
        let allowed = self
            .look(move |own| {
                let mut whole: Value = serde_json::from_str(&frame).ok()?;
                own.outbound(&mut whole["message"])
                    .then(|| whole.to_string())
            })
            .await??;
        if let Some(id) = streams {
            let mut agents = self.agents.lock().expect("scope agents");
            agents.retain(|_, seen| seen.elapsed() < REMEMBER);
            agents.insert(id, Instant::now());
        }
        Some(allowed)
    }

    /// Those of the paths that the session reaches.
    pub(crate) async fn reached(&self, mut paths: HashSet<String>) -> HashSet<String> {
        self.look(move |own| {
            paths.retain(|path| own.reach.path(path));
            paths
        })
        .await
        .unwrap_or_default()
    }

    /// `root` is the directory that was searched, if not the home directory.
    pub(crate) async fn suggestions(
        &self,
        root: Option<String>,
        found: &mut DirectorySuggestionsResponsePayload,
    ) {
        let mut paths = found.directories.clone();
        paths.extend(found.entries.iter().map(|entry| entry.path.clone()));
        let allowed = self
            .look(move |own| {
                let root = root.as_deref().unwrap_or("~");
                paths.retain(|path| own.reach.file(root, Some(path)));
                paths
            })
            .await
            .unwrap_or_default();
        found.directories.retain(|path| allowed.contains(path));
        found.entries.retain(|entry| allowed.contains(&entry.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_permission_that_came_and_went_is_missed() {
        use DaemonPermission::{DaemonRead, WorkspaceRead};
        let held = Held {
            ever: vec![DaemonRead],
            left: None,
        };
        let guard = Guard {
            services: Weak::new(),
            limits: watch::channel(Limits::default()).1,
            held: RwLock::new(held),
            agents: Mutex::default(),
        };
        guard.changed(&[DaemonRead, WorkspaceRead]);
        assert!(!guard.filters());
        guard.changed(&[DaemonRead]);
        assert!(guard.filters());
        for (kind, heard) in [
            ("fs.file.update", false),
            ("hosts.changed", true),
            ("pong", true),
        ] {
            let frame = json!({"type":"session","message":{"type":kind}}).to_string();
            assert_eq!(guard.outbound(frame).await.is_some(), heard, "{kind}");
        }
    }

    fn scope(value: Value) -> SessionScope {
        normalize(serde_json::from_value(value).unwrap())
    }

    fn reach(scope_value: Value, root: &str) -> Reach {
        let workspace = |id: &str, project: Option<&str>, dir: &str| Workspace {
            id: id.to_owned(),
            project_id: project.map(str::to_owned),
            cwd: format!("{root}/{dir}"),
            archived: false,
        };
        Reach {
            scope: scope(scope_value),
            projects: ["a", "b"]
                .map(|id| Project {
                    id: id.to_owned(),
                    root: format!("{root}/{id}"),
                })
                .into(),
            workspaces: vec![
                workspace("wa", Some("a"), "a"),
                workspace("wa2", Some("a"), "a/nested"),
                workspace("wb", Some("b"), "b"),
                workspace("loose", None, "loose"),
                workspace("loose2", None, "loose"),
            ],
        }
    }

    #[test]
    fn scopes_have_in_common_what_both_reach() {
        let both = intersect(
            scope(json!({"projectIds": ["a", "b", "a"], "pathPrefixes": ["/x/one", "/x/two/in"]})),
            scope(json!({"projectIds": ["b", "c"], "workspaceIds": ["w"],
                "pathPrefixes": ["/x/one/deep", "/x/one", "/x/two", "/x/one-more"]})),
        );
        assert_eq!(
            json!(both),
            json!({"projectIds": ["b"], "workspaceIds": ["w"],
                "pathPrefixes": ["/x/one", "/x/two/in"]})
        );
        let apart = intersect(
            scope(json!({"pathPrefixes": ["/x"]})),
            scope(json!({"pathPrefixes": ["/y"]})),
        );
        assert_eq!(apart.path_prefixes, Some(vec![]));
    }

    #[test]
    fn paths_do_not_lead_out_of_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        for name in ["a/nested", "a-more", "b", "loose"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        std::os::unix::fs::symlink(dir.path().join("b"), dir.path().join("a/link")).unwrap();
        let at = |name: &str| format!("{root}/{name}");
        let own = reach(json!({"pathPrefixes": [at("a")]}), root);
        assert!(own.path(&at("a/new/file")) && own.file(&at("a"), Some("new")));
        assert!(!own.path(&at("a-more")) && !own.path(&at("a/link")) && !own.path(root));
        for escape in ["../b/x", "link/x", &at("b/x")] {
            assert!(!own.file(&at("a"), Some(escape)), "{escape}");
        }
        assert!(own.project_id("a") && !own.project_id("b"));
        assert!(own.workspace_id("wa") && !own.workspace_id("wb"));
        let none = reach(json!({"pathPrefixes": []}), root);
        assert!(!none.path(&at("a")) && !none.workspace_id("wa"));
    }

    #[test]
    fn ids_reach_the_directories_they_stand_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        for name in ["a/nested", "b", "loose"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let at = |name: &str| format!("{root}/{name}");
        let own = reach(json!({"workspaceIds": ["wa"]}), root);
        assert!(own.path(&at("a/x")) && !own.path(&at("a/nested/x")) && !own.path(&at("b")));
        assert!(!own.file(&at("a"), Some("nested/x")) && !own.file(&at("a"), Some("../b")));
        assert!(own.project_id("a") && !own.project_id("b"));
        assert!(own.location(Some("wa"), None) && !own.location(None, Some(&at("a"))));
        for id in ["loose", "loose2"] {
            assert!(reach(json!({"workspaceIds": [id]}), root).path(&at("loose/x")));
        }
        let own = reach(json!({"projectIds": ["a"]}), root);
        assert!(own.workspace_id("wa") && own.workspace_id("wa2"));
        assert!(!own.workspace_id("loose") && !own.path(root));
        assert!(own.location(None, Some(&at("a/x"))) && !own.location(None, Some(&at("b/x"))));
    }
}
