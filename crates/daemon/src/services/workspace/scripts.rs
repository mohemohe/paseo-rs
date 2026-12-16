use super::{WorkspaceRecord, WorkspaceUpdatePublisher};
use paseo_core::paseo_config::{PaseoConfig, ScriptConfig, load_paseo_config};
use paseo_protocol::{
    DaemonPermission, ScriptStatusUpdatePayload, SessionEventSubscription, WorkspaceScript,
    WorkspaceScriptLifecycle as Lifecycle, WorkspaceScriptType as Kind,
};
use std::{collections::HashMap, net::TcpListener, path::Path, process::Stdio, sync::Mutex};
use tokio::{
    process::Command,
    sync::{broadcast, watch},
};

use super::{SessionContext, WorkspaceService};
use paseo_protocol::{
    OptionalNullable, SessionOutboundMessage, StartWorkspaceScriptRequestPayload,
    StartWorkspaceScriptResponsePayload, WorkspaceScriptListRequestPayload,
    WorkspaceScriptListResponsePayload, WorkspaceScriptStartRequestPayload,
    WorkspaceScriptStartResponsePayload, WorkspaceScriptStopRequestPayload,
    WorkspaceScriptStopResponsePayload,
};
impl WorkspaceService {
    pub(crate) async fn handle_workspace_script_list(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptListRequestPayload,
    ) {
        let result = self
            .script_workspace(&request.workspace_id)
            .await
            .map(|w| self.inner.scripts.snapshot(&w));
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptListResponse {
            payload: Box::new(WorkspaceScriptListResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: None,
                script: OptionalNullable::Missing,
                scripts: Some(result.as_ref().cloned().unwrap_or_default()),
                error: result.err().into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_script_start(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptStartRequestPayload,
    ) {
        let result = self
            .start_script(&request.workspace_id, &request.script_name)
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptStartResponse {
            payload: Box::new(WorkspaceScriptStartResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: Some(request.script_name),
                script: result.as_ref().map_or(OptionalNullable::Null, |s| {
                    OptionalNullable::Value(s.clone())
                }),
                scripts: None,
                error: result.err().into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_script_stop(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptStopRequestPayload,
    ) {
        let result = self
            .stop_script(&request.workspace_id, &request.script_name)
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptStopResponse {
            payload: Box::new(WorkspaceScriptStopResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: Some(request.script_name),
                script: result.as_ref().map_or(OptionalNullable::Null, |s| {
                    OptionalNullable::Value(s.clone())
                }),
                scripts: None,
                error: result.err().into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_start_workspace_script(
        &self,
        ctx: &SessionContext,
        request: StartWorkspaceScriptRequestPayload,
    ) {
        let result = self
            .start_script(&request.workspace_id, &request.script_name)
            .await;
        ctx.send_session(SessionOutboundMessage::StartWorkspaceScriptResponse {
            payload: Box::new(StartWorkspaceScriptResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                script_name: request.script_name,
                terminal_id: None.into(),
                error: result.err().into(),
            }),
        })
        .await;
    }
}

#[derive(Default)]
struct Runtime {
    stop: Option<watch::Sender<bool>>,
    port: Option<u16>,
    exit_code: Option<i32>,
}

#[derive(Default)]
struct State {
    shutdown: bool,
    workspaces: HashMap<String, HashMap<String, Runtime>>,
}

pub(super) struct Scripts {
    state: Mutex<State>,
    updates: broadcast::Sender<ScriptStatusUpdatePayload>,
}

impl Default for Scripts {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            updates: broadcast::channel(128).0,
        }
    }
}

fn configured_port(config: &ScriptConfig) -> Option<u16> {
    config
        .port
        .filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p))
        .map(|p| p as u16)
}

fn project(name: &str, config: &ScriptConfig, runtime: Option<&Runtime>) -> WorkspaceScript {
    let running = runtime.is_some_and(|r| r.stop.is_some());
    WorkspaceScript {
        script_name: name.into(),
        hostname: name.into(),
        kind: if config.service {
            Kind::Service
        } else {
            Kind::Script
        },
        port: (if running && config.service {
            runtime.and_then(|r| r.port)
        } else {
            configured_port(config)
        })
        .map(u64::from)
        .into(),
        lifecycle: if running {
            Lifecycle::Running
        } else {
            Lifecycle::Stopped
        },
        exit_code: runtime.and_then(|r| r.exit_code).map(f64::from),
        terminal_id: None,
        health: None.into(),
        proxy_url: None,
        local_proxy_url: OptionalNullable::Null,
        public_proxy_url: OptionalNullable::Null,
        tunnel: OptionalNullable::Null,
    }
}

impl Scripts {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("script state poisoned")
    }

    pub(super) fn snapshot(&self, w: &WorkspaceRecord) -> Vec<WorkspaceScript> {
        let config = load_paseo_config(Path::new(&w.cwd))
            .ok()
            .flatten()
            .unwrap_or_default();
        let state = self.state();
        let entries = state.workspaces.get(&w.workspace_id);
        let mut scripts: Vec<_> = config
            .scripts
            .iter()
            .map(|(name, c)| project(name, c, entries.and_then(|m| m.get(name))))
            .collect();
        // Keep a running command stoppable even after a config edit.
        if let Some(entries) = entries {
            for (name, r) in entries {
                if r.stop.is_some() && !config.scripts.contains_key(name) {
                    scripts.push(project(
                        name,
                        &ScriptConfig {
                            command: String::new(),
                            service: r.port.is_some(),
                            port: None,
                        },
                        Some(r),
                    ));
                }
            }
        }
        scripts.sort_by_cached_key(|s| s.script_name.to_lowercase());
        scripts
    }

    pub(super) async fn stop_all(&self, id: Option<&str>) {
        let stops = {
            let mut state = self.state();
            state.shutdown |= id.is_none();
            state
                .workspaces
                .iter()
                .filter(|(key, _)| id.is_none_or(|id| id == *key))
                .flat_map(|(_, m)| m.values().filter_map(|r| r.stop.clone()))
                .collect::<Vec<_>>()
        };
        for stop in &stops {
            stop.send_replace(true);
        }
        for stop in stops {
            stop.closed().await;
        }
    }
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

fn worktree_port(root: &Path) -> Option<u16> {
    let git = std::fs::read_to_string(root.join(".git")).ok()?;
    let dir = root.join(git.trim().strip_prefix("gitdir:")?.trim());
    let data = std::fs::read(dir.join("paseo/worktree.json")).ok()?;
    let metadata: serde_json::Value = serde_json::from_slice(&data).ok()?;
    metadata["runtime"]["worktreePort"]
        .as_u64()?
        .try_into()
        .ok()
}

fn service_env(
    cmd: &mut Command,
    config: &PaseoConfig,
    entries: &mut HashMap<String, Runtime>,
    name: &str,
) -> Result<(), String> {
    cmd.env("HOST", "127.0.0.1");
    for (peer, c) in &config.scripts {
        if !c.service {
            continue;
        }
        let r = entries.entry(peer.clone()).or_default();
        if r.stop.is_none() {
            r.port = configured_port(c).or(r.port);
        }
        let port = match r.port {
            Some(p) => p,
            None => *r.port.insert(free_port()?),
        };
        let key = peer
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("_")
            .to_ascii_uppercase();
        let url = format!("http://localhost:{port}");
        cmd.env(format!("PASEO_SERVICE_{key}_PORT"), port.to_string())
            .env(format!("PASEO_SERVICE_{key}_URL"), &url);
        if peer == name {
            cmd.env("PASEO_PORT", port.to_string())
                .env("PASEO_URL", url);
        }
    }
    Ok(())
}

impl WorkspaceUpdatePublisher {
    async fn script_changed(&self, w: &WorkspaceRecord) {
        let scripts = &self.inner.scripts;
        let _ = scripts.updates.send(ScriptStatusUpdatePayload {
            subscription_id: None,
            workspace_id: w.workspace_id.clone(),
            scripts: scripts.snapshot(w),
        });
        self.publish_agent_status(&w.workspace_id).await;
    }
}

impl WorkspaceService {
    pub(crate) fn register_script_source(&self, ctx: &SessionContext) {
        if !ctx.has_any_permission(&[DaemonPermission::WorkspaceRead]) {
            return;
        }
        let ctx = ctx.clone();
        let mut disconnect = ctx.disconnect_watch();
        let mut updates = self.inner.scripts.updates.subscribe();
        tokio::spawn(async move {
            loop {
                let update = tokio::select! {
                    _=disconnect.wait_for(|closed|*closed)=>break,
                    result=updates.recv()=>match result{
                        Ok(update)=>update,
                        Err(broadcast::error::RecvError::Lagged(_))=>continue,
                        Err(_)=>break,
                    }
                };
                let deliveries = ctx.event_deliveries(SessionEventSubscription::ScriptStatusUpdate);
                if deliveries.is_empty() && !ctx.owned_subscriptions() {
                    ctx.send_session(SessionOutboundMessage::ScriptStatusUpdate {
                        payload: Box::new(update),
                    })
                    .await;
                    continue;
                }
                for (outbound, id) in deliveries {
                    outbound
                        .send_session(SessionOutboundMessage::ScriptStatusUpdate {
                            payload: Box::new(ScriptStatusUpdatePayload {
                                subscription_id: ctx.owned_frame_tag(&id),
                                ..update.clone()
                            }),
                        })
                        .await;
                }
            }
        });
    }

    pub(crate) async fn shutdown_scripts(&self) {
        self.inner.scripts.stop_all(None).await;
    }

    async fn script_workspace(&self, id: &str) -> Result<WorkspaceRecord, String> {
        let inner = self.inner.clone();
        let key = id.to_owned();
        tokio::task::spawn_blocking(move || inner.workspaces.get(&key))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
            .filter(|w| w.archived_at.as_option().is_none())
            .ok_or_else(|| format!("Workspace not found: {id}"))
    }

    async fn stop_script(&self, id: &str, name: &str) -> Result<WorkspaceScript, String> {
        let w = self.script_workspace(id).await?;
        let stop = self
            .inner
            .scripts
            .state()
            .workspaces
            .get(id)
            .and_then(|m| m.get(name))
            .and_then(|r| r.stop.clone())
            .ok_or_else(|| format!("Script '{name}' is not running"))?;
        stop.send_replace(true);
        stop.closed().await;
        self.inner
            .scripts
            .snapshot(&w)
            .into_iter()
            .find(|s| s.script_name == name)
            .ok_or_else(|| format!("Script '{name}' is not configured in paseo.json"))
    }

    async fn start_script(&self, id: &str, name: &str) -> Result<WorkspaceScript, String> {
        let w = self.script_workspace(id).await?;
        let config = load_paseo_config(Path::new(&w.cwd))
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let c = config
            .scripts
            .get(name)
            .ok_or_else(|| format!("Script '{name}' is not configured in paseo.json"))?;
        let root = w.worktree_root.as_deref().unwrap_or(&w.cwd);
        let source = w.main_repo_root.as_deref().unwrap_or(root);
        let mut cmd = Command::new("bash");
        cmd.args(["-c", &c.command])
            .current_dir(&w.cwd)
            .env_remove("BASH_ENV")
            .env_remove("PASEO_PASSWORD")
            .env("PASEO_SOURCE_CHECKOUT_PATH", source)
            .env("PASEO_ROOT_PATH", source)
            .env("PASEO_WORKTREE_PATH", root)
            .env("PASEO_BRANCH_NAME", w.branch.as_deref().unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let port = match worktree_port(Path::new(root)) {
            Some(p) => p,
            None => free_port()?,
        };
        cmd.env("PASEO_WORKTREE_PORT", port.to_string());
        let mut state = self.inner.scripts.state();
        if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
            return Err("Workspace is closing".into());
        }
        let entries = state.workspaces.entry(id.into()).or_default();
        if let Some(r) = entries.get(name).filter(|r| r.stop.is_some()) {
            return Ok(project(name, c, Some(r)));
        }
        if c.service {
            service_env(&mut cmd, &config, entries, name)?;
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let pid = child.id().expect("just spawned");
        let (cancel, mut stop) = watch::channel(false);
        let r = entries.entry(name.into()).or_default();
        if !c.service {
            r.port = None;
        }
        r.stop = Some(cancel);
        r.exit_code = None;
        let script = project(name, c, Some(r));
        let publisher = self.update_publisher();
        let name = name.to_owned();
        tokio::spawn(async move {
            publisher.script_changed(&w).await;
            let status = tokio::select! {
                status = child.wait() => status,
                _ = stop.changed() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // A shell can exit with background jobs still in its process group.
            let _ = Command::new("/bin/kill")
                .arg("-KILL")
                .arg(format!("-{pid}"))
                .stderr(Stdio::null())
                .status()
                .await;
            {
                let mut state = publisher.inner.scripts.state();
                let r = state
                    .workspaces
                    .get_mut(&w.workspace_id)
                    .unwrap()
                    .get_mut(&name)
                    .unwrap();
                r.stop = None;
                r.exit_code = status.ok().and_then(|s| s.code());
            }
            publisher.script_changed(&w).await;
        });
        Ok(script)
    }
}
