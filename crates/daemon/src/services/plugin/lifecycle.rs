//! Hooks around the workspaces, agents and commands of this daemon (upstream `plugins/lifecycle`).
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use paseo_core::agent_storage::StoredAgentRecord;
use paseo_core::registry::WorkspaceRecord;
use paseo_protocol::{
    AgentCreateFields, AgentSessionConfig, EntityMetadata, WorkspaceCreateRequestPayload,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::PluginHookAgent;
use super::runtime_controller::worktree::{HOOK_TIMEOUT, WorktreeCall, controller};

const AGENT_CREATE: &str = "agent.create.before";
const COMMAND_RUN: &str = "command.run.before";
const TERMINAL_CREATE: &str = "terminal.create.before";
const WORKSPACE_CREATE: &str = "workspace.create.before";

/// Tells every plugin with the hook, without waiting for any of them.
pub(crate) fn emit(home: &Path, hook: &'static str, payload: impl FnOnce() -> Value) {
    if let Some(runtime) = controller(home) {
        runtime.emit(hook, payload);
    }
}

pub(crate) fn has_hook(home: &Path, hook: &'static str) -> bool {
    controller(home)
        .is_some_and(|runtime| !runtime.workers_for(WorktreeCall::Hook(hook)).is_empty())
}

pub(crate) fn emit_workspace(home: &Path, hook: &'static str, workspace: &WorkspaceRecord) {
    emit(
        home,
        hook,
        || json!({"workspace": hook_workspace(workspace)}),
    );
}

/// Plugins do not hear about the agents Paseo starts for itself.
pub(crate) fn emit_agent(home: &Path, hook: &'static str, agent: &StoredAgentRecord) {
    if agent.internal != Some(true) {
        emit(home, hook, || json!({"agent": PluginHookAgent::of(agent)}));
    }
}

pub(super) fn hook_workspace(workspace: &WorkspaceRecord) -> Value {
    json!({
        "id": workspace.workspace_id,
        "projectId": workspace.project_id,
        "cwd": workspace.cwd,
        "name": workspace.title,
        "archivedAt": workspace.archived_at,
        "untrusted": workspace.untrusted_source.is_some(),
        "metadata": workspace.metadata,
    })
}

impl PluginHookAgent {
    pub(crate) fn of(record: &StoredAgentRecord) -> Self {
        Self {
            id: record.id.clone(),
            workspace_id: record.workspace_id.clone(),
            parent_agent_id: record.labels.get("paseo.parent-agent-id").cloned(),
            provider: record.provider.clone(),
            cwd: record.cwd.clone(),
            title: record.title.as_option().cloned(),
            background: record.background.unwrap_or_default(),
            metadata: record.metadata.clone(),
        }
    }
}

/// Lets each plugin replace the request in turn. A failing hook fails the operation. Blocking.
///
/// `launch_fields` are the launch controls the operation supports; `accept` checks an answer
/// against the request before it and returns the next request.
fn before(
    home: &Path,
    hook: &'static str,
    mut request: Value,
    launch_fields: &[&str],
    deadline: Option<Instant>,
    accept: impl Fn(&Value, Value) -> Result<Value, String>,
) -> Result<Value, String> {
    let Some(runtime) = controller(home) else {
        return Ok(request);
    };
    runtime.required.ready_blocking()?;
    let call = WorktreeCall::Hook(hook);
    for (id, worker) in runtime.workers_for(call) {
        let timeout = deadline.map_or(HOOK_TIMEOUT, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(HOOK_TIMEOUT)
        });
        if timeout.is_zero() {
            return Err(call.failure(&id, "Timed out"));
        }
        request = worker
            .invoke(&id, call, request.clone(), timeout)
            .and_then(|answer| match answer {
                None => Ok(request),
                Some(answer) => {
                    reject_launch_controls(hook, &answer, launch_fields)?;
                    accept(&request, answer)
                }
            })
            .map_err(|error| call.failure(&id, &error))?;
    }
    Ok(request)
}

/// A plugin that asks for a sandbox or a tool where none applies must not believe it got one.
fn reject_launch_controls(hook: &str, answer: &Value, supported: &[&str]) -> Result<(), String> {
    let fields = answer
        .as_object()
        .ok_or_else(|| format!("Invalid {hook} request"))?;
    let refused: Vec<_> = ["wrap", "env", "mcpServers", "appendSystemPrompt", "tools"]
        .into_iter()
        .filter(|field| fields.contains_key(*field) && !supported.contains(field))
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(format!("{hook} does not support {}", refused.join(", ")))
    }
}

/// The request to provision instead of `payload`. The initial agent stays the caller's.
pub(crate) fn before_workspace_create(
    home: &Path,
    payload: &WorkspaceCreateRequestPayload,
) -> Result<WorkspaceCreateRequestPayload, String> {
    if !has_work(home, WORKSPACE_CREATE) {
        return Ok(payload.clone());
    }
    let parse = |mut request: Value| {
        request["requestId"] = json!(payload.request_id);
        serde_json::from_value::<WorkspaceCreateRequestPayload>(request)
            .map_err(|error| error.to_string())
    };
    let serialize = |payload: &WorkspaceCreateRequestPayload| {
        let mut request = serde_json::to_value(payload).map_err(|error| error.to_string())?;
        request
            .as_object_mut()
            .expect("a request is an object")
            .remove("requestId");
        Ok::<_, String>(request)
    };
    let request = before(
        home,
        WORKSPACE_CREATE,
        serialize(payload)?,
        &[],
        None,
        |previous, answer| {
            let mut next = serialize(&parse(answer)?)?;
            // Omitted means unchanged.
            if next.get("metadata").is_none()
                && let Some(metadata) = previous.get("metadata")
            {
                next["metadata"] = metadata.clone();
            }
            Ok(next)
        },
    )?;
    Ok(WorkspaceCreateRequestPayload {
        agent: payload.agent.clone(),
        workspace_id: payload.workspace_id.clone(),
        idempotency_key: payload.idempotency_key.clone(),
        subscribe: payload.subscribe,
        ..parse(request)?
    })
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentCreation {
    config: AgentSessionConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<BTreeMap<String, String>>,
    metadata: Option<EntityMetadata>,
    workspace_id: Option<String>,
}

/// Lets plugins change the config, environment and metadata of a new agent.
pub(crate) async fn before_agent_create(
    home: &Path,
    fields: &mut AgentCreateFields,
    cwd: &str,
    workspace_id: &str,
) -> Result<(), String> {
    if fields.internal == Some(true) || !has_work(home, AGENT_CREATE) {
        return Ok(());
    }
    let mut config = fields.config.clone();
    config.cwd = cwd.to_owned();
    let request = AgentCreation {
        config,
        env: fields.env.clone(),
        metadata: Some(fields.metadata.clone().unwrap_or_default()),
        workspace_id: Some(workspace_id.to_owned()),
    };
    let home = home.to_owned();
    let answer = super::caller::spawn_blocking(move || {
        let request = serde_json::to_value(request).map_err(|error| error.to_string())?;
        let request = before(&home, AGENT_CREATE, request, &["env"], None, accept_agent)?;
        serde_json::from_value::<AgentCreation>(request).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    fields.config = answer.config;
    fields.env = answer.env;
    fields.metadata = answer.metadata;
    Ok(())
}

fn accept_agent(previous: &Value, answer: Value) -> Result<Value, String> {
    let mut next: AgentCreation =
        serde_json::from_value(answer).map_err(|error| error.to_string())?;
    let previous: AgentCreation =
        serde_json::from_value(previous.clone()).map_err(|error| error.to_string())?;
    if next.config.cwd != previous.config.cwd {
        return Err(format!(
            "{AGENT_CREATE} hooks cannot change the workspace directory"
        ));
    }
    if next.workspace_id.is_some() && next.workspace_id != previous.workspace_id {
        return Err(format!("{AGENT_CREATE} hooks cannot change the workspace"));
    }
    next.workspace_id = previous.workspace_id;
    next.metadata = next.metadata.or(previous.metadata);
    serde_json::to_value(next).map_err(|error| error.to_string())
}

/// How to start a program once the plugins saw it.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Launch {
    pub(crate) env: BTreeMap<String, String>,
    /// An absolute executable and its arguments, or nothing.
    #[serde(default)]
    wrap: Vec<String>,
}

impl Launch {
    pub(crate) fn wraps(&self) -> bool {
        !self.wrap.is_empty()
    }

    /// The program to run and its arguments, behind the wrap a plugin selected.
    pub(crate) fn command(&self, program: &str, args: &[&str]) -> (String, Vec<String>) {
        let mut line = self
            .wrap
            .iter()
            .cloned()
            .chain(std::iter::once(program.to_owned()))
            .chain(args.iter().map(|arg| (*arg).to_owned()));
        let program = line.next().expect("the line has the program");
        (program, line.collect())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalLaunch<'a> {
    pub(crate) workspace_id: &'a str,
    pub(crate) cwd: &'a str,
    /// `client`, `agent`, `script` or `worktree`.
    pub(crate) source: &'static str,
    pub(crate) name: Option<&'a str>,
    pub(crate) command: Option<&'a str>,
    pub(crate) args: &'a [String],
    pub(crate) input: Option<&'a str>,
    pub(crate) env: BTreeMap<String, String>,
}

pub(crate) async fn before_terminal_create(
    home: &Path,
    launch: TerminalLaunch<'_>,
) -> Result<Launch, String> {
    if !has_work(home, TERMINAL_CREATE) {
        return Ok(Launch {
            env: launch.env,
            wrap: Vec::new(),
        });
    }
    let request = serde_json::to_value(launch).map_err(|error| error.to_string())?;
    let home = home.to_owned();
    super::caller::spawn_blocking(move || before_launch(&home, TERMINAL_CREATE, request, None))
        .await
        .map_err(|error| error.to_string())?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandLaunch<'a> {
    pub(crate) workspace_id: &'a str,
    pub(crate) cwd: &'a str,
    /// `setup` or `teardown`.
    pub(crate) purpose: &'static str,
    pub(crate) command: &'a str,
    pub(crate) env: BTreeMap<String, String>,
}

/// Blocking. `deadline` also bounds the plugins.
pub(crate) fn before_command_run(
    home: &Path,
    launch: CommandLaunch<'_>,
    deadline: Option<Instant>,
) -> Result<Launch, String> {
    if !has_work(home, COMMAND_RUN) {
        return Ok(Launch {
            env: launch.env,
            wrap: Vec::new(),
        });
    }
    let request = serde_json::to_value(launch).map_err(|error| error.to_string())?;
    before_launch(home, COMMAND_RUN, request, deadline)
}

fn has_work(home: &Path, hook: &'static str) -> bool {
    controller(home).is_some_and(|runtime| runtime.may_decide(hook))
}

fn before_launch(
    home: &Path,
    hook: &'static str,
    request: Value,
    deadline: Option<Instant>,
) -> Result<Launch, String> {
    let request = before(
        home,
        hook,
        request,
        &["env", "wrap"],
        deadline,
        |previous, answer| accept_launch(hook, previous, answer),
    )?;
    serde_json::from_value(request).map_err(|error| error.to_string())
}

fn accept_launch(hook: &str, previous: &Value, mut answer: Value) -> Result<Value, String> {
    let mut next = previous.clone();
    for (field, value) in previous.as_object().expect("a request is an object") {
        if !matches!(field.as_str(), "env" | "wrap") && &answer[field] != value {
            return Err(format!("{hook} hooks can only change env and wrap"));
        }
    }
    next["env"] = answer["env"].take();
    let wrap = answer["wrap"].take();
    if !wrap.is_null() {
        // One wrap per operation, so two sandboxes never silently replace each other.
        if previous
            .get("wrap")
            .is_some_and(|selected| selected != &wrap)
        {
            return Err(format!(
                "{hook} hooks cannot change a wrap an earlier hook selected"
            ));
        }
        next["wrap"] = wrap;
    }
    let launch: Launch = serde_json::from_value(next.clone()).map_err(|error| error.to_string())?;
    if next.get("wrap").is_some()
        && !launch
            .wrap
            .first()
            .is_some_and(|program| Path::new(program).is_absolute())
    {
        return Err("wrap executable must be an absolute path".into());
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_hook_changes_only_env_and_wrap() {
        let request = json!({"cwd": "/w", "name": null, "args": ["-l"], "env": {"A": "1"}});
        let answer = |changes: Value| {
            let mut answer = request.clone();
            answer
                .as_object_mut()
                .unwrap()
                .extend(changes.as_object().unwrap().clone());
            answer
        };
        let next = accept_launch(
            COMMAND_RUN,
            &request,
            answer(json!({"env": {"B": "2"}, "wrap": ["/bin/box", "-x"]})),
        )
        .unwrap();
        let launch: Launch = serde_json::from_value(next.clone()).unwrap();
        assert_eq!(launch.env, BTreeMap::from([("B".into(), "2".into())]));
        assert_eq!(
            launch.command("bash", &["-c", "true"]),
            (
                "/bin/box".into(),
                ["-x", "bash", "-c", "true"].map(String::from).to_vec()
            )
        );
        // A later hook may leave out or repeat the wrap, but not replace it.
        let kept = accept_launch(COMMAND_RUN, &next, answer(json!({}))).unwrap();
        assert_eq!(kept["wrap"], next["wrap"]);
        for (changes, error) in [
            (
                json!({"cwd": "/other"}),
                "command.run.before hooks can only change env and wrap",
            ),
            (
                json!({"wrap": ["/bin/other"]}),
                "command.run.before hooks cannot change a wrap an earlier hook selected",
            ),
        ] {
            assert_eq!(
                accept_launch(COMMAND_RUN, &next, answer(changes)).unwrap_err(),
                error
            );
        }
        for wrap in [json!(["box"]), json!([])] {
            assert_eq!(
                accept_launch(COMMAND_RUN, &request, answer(json!({"wrap": wrap}))).unwrap_err(),
                "wrap executable must be an absolute path"
            );
        }
        accept_launch(COMMAND_RUN, &request, answer(json!({"env": {"A": 1}}))).unwrap_err();
    }

    #[test]
    fn launch_controls_are_refused_where_they_do_not_apply() {
        assert_eq!(
            reject_launch_controls(
                AGENT_CREATE,
                &json!({"env": {}, "wrap": [], "tools": []}),
                &["env"]
            ),
            Err("agent.create.before does not support wrap, tools".into())
        );
        assert_eq!(
            reject_launch_controls(WORKSPACE_CREATE, &json!([]), &[]),
            Err("Invalid workspace.create.before request".into())
        );
    }
}
