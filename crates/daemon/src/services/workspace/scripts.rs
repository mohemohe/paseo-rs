#[path = "script_health.rs"]
mod script_health;

use super::{
    KeyedLocks, WorkspaceRecord, WorkspaceUpdatePublisher,
    service_port_allocator::Allocator,
    service_port_registry::{Plan, Registry, env_name},
};
use crate::{integrations::TunnelProvider, services::tunnels::TunnelService};
use paseo_core::paseo_config::{ScriptConfig, load_paseo_config};
use paseo_protocol::{
    DaemonPermission, ScriptStatusUpdatePayload, SessionEventSubscription, WorkspaceScript,
    WorkspaceScriptLifecycle as Lifecycle, WorkspaceScriptType as Kind,
};
use paseo_protocol::{
    ScriptTunnel, TunnelExposure, TunnelExposureOpenRequestPayload, TunnelState,
    WorkspaceScriptTunnelCloseRequestPayload, WorkspaceScriptTunnelOpenRequestPayload,
    WorkspaceScriptTunnelResponsePayload,
};
use std::sync::Arc;
use std::{collections::HashMap, net::TcpListener, path::Path, process::Stdio, sync::Mutex};
use tokio::{
    process::Command,
    sync::{broadcast, watch},
};
use unicode_normalization::UnicodeNormalization;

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
                terminal_id: result
                    .as_ref()
                    .ok()
                    .and_then(|s| s.terminal_id.clone())
                    .into(),
                error: result.err().into(),
            }),
        })
        .await;
    }
}

#[derive(Default)]
struct Runtime {
    stop: Option<watch::Sender<bool>>,
    service: Option<script_health::Service>,
    terminal_id: Option<String>,
    exit_code: Option<i32>,
}

#[derive(Default)]
struct State {
    shutdown: bool,
    monitor: Option<tokio::task::AbortHandle>,
    plans: HashMap<String, Plan>,
    workspaces: HashMap<String, HashMap<String, Runtime>>,
}

pub(super) struct Scripts {
    tunnels: TunnelService,
    state: Mutex<State>,
    registry: Registry,
    gates: KeyedLocks,
    updates: broadcast::Sender<ScriptStatusUpdatePayload>,
}

impl Default for Scripts {
    fn default() -> Self {
        Self {
            tunnels: TunnelService::default(),
            state: Mutex::default(),
            registry: Registry::default(),
            gates: KeyedLocks::default(),
            updates: broadcast::channel(128).0,
        }
    }
}

pub(super) fn configured_port(config: &ScriptConfig) -> Option<u16> {
    config
        .port
        .filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p))
        .map(|p| p as u16)
}

fn service_id(workspace_id: &str, name: &str) -> String {
    format!("service:{workspace_id}:{name}")
}

fn tunnel_label(value: &str) -> String {
    let mut label = String::new();
    for c in value
        .to_lowercase()
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
    {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            label.push(c);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    if label.ends_with('-') {
        label.pop();
    }
    if label.is_empty() {
        "untitled".into()
    } else {
        label
    }
}

fn tunnel_slug(name: &str, branch: Option<&str>, project: &str) -> String {
    let mut parts = vec![tunnel_label(name)];
    if let Some(branch) = branch
        .map(str::trim)
        .filter(|b| !matches!(*b, "" | "main" | "master"))
    {
        parts.push(tunnel_label(branch));
    }
    parts.push(tunnel_label(project));
    let slug = parts.join("--");
    if slug.len() <= 63 {
        return slug;
    }
    let hash = slug.bytes().fold(0x811c9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x01000193)
    });
    format!("{}--{hash:08x}", slug[..53].trim_end_matches('-'))
}

impl Scripts {
    fn project(
        &self,
        id: &str,
        name: &str,
        config: &ScriptConfig,
        runtime: Option<&Runtime>,
    ) -> WorkspaceScript {
        let running = runtime.is_some_and(|r| r.stop.is_some());
        let exposure = if running && config.service {
            self.tunnels.get(&service_id(id, name))
        } else {
            None
        };
        let proxy_url = exposure
            .as_ref()
            .filter(|e| e.state == TunnelState::Ready)
            .and_then(|e| e.url.0.clone());
        let tunnel = exposure.map(|e| ScriptTunnel {
            exposure_id: e.id,
            provider_id: e.provider_id,
            state: e.state,
            url: e.url,
            stability: e.stability,
            detail: e.detail,
            error: e.error,
        });
        WorkspaceScript {
            script_name: name.into(),
            hostname: name.into(),
            kind: if config.service {
                Kind::Service
            } else {
                Kind::Script
            },
            port: (if running && config.service {
                runtime.and_then(|r| r.service.as_ref()).map(|s| s.port)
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
            terminal_id: runtime.and_then(|r| r.terminal_id.clone()),
            health: runtime
                .filter(|_| running && config.service)
                .and_then(|r| r.service.as_ref()?.health)
                .into(),
            public_proxy_url: proxy_url
                .clone()
                .map_or(OptionalNullable::Null, OptionalNullable::Value),
            proxy_url,
            local_proxy_url: OptionalNullable::Null,
            tunnel: tunnel.map_or(OptionalNullable::Null, |t| {
                OptionalNullable::Value(serde_json::json!(t))
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("script state poisoned")
    }

    pub(super) fn snapshot(&self, w: &WorkspaceRecord) -> Vec<WorkspaceScript> {
        self.snapshot_at(&w.workspace_id, &w.cwd)
    }

    fn snapshot_at(&self, id: &str, cwd: &str) -> Vec<WorkspaceScript> {
        let config = load_paseo_config(Path::new(cwd))
            .ok()
            .flatten()
            .unwrap_or_default();
        let state = self.state();
        let entries = state.workspaces.get(id);
        let mut scripts: Vec<_> = config
            .scripts
            .iter()
            .map(|(name, c)| self.project(id, name, c, entries.and_then(|m| m.get(name))))
            .collect();
        // Keep a running command stoppable even after a config edit.
        if let Some(entries) = entries {
            for (name, r) in entries {
                if r.stop.is_some() && !config.scripts.contains_key(name) {
                    scripts.push(self.project(
                        id,
                        name,
                        &ScriptConfig {
                            command: String::new(),
                            service: r.service.is_some(),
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
            if state.shutdown
                && let Some(task) = state.monitor.take()
            {
                task.abort();
            }
            if let Some(id) = id {
                state.plans.remove(id);
            } else {
                state.plans.clear();
            }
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
        if let Some(id) = id {
            let prefix = format!("service:{id}:");
            for e in self.tunnels.list() {
                if e.id.starts_with(&prefix) {
                    self.tunnels.close(&e.id).await;
                }
            }
        }
    }
}

pub(super) fn free_port() -> Result<u16, String> {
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

fn service_host(host: Option<std::net::IpAddr>) -> &'static str {
    if host.is_some_and(|ip| !ip.is_loopback()) {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    }
}

fn service_env(plan: &Plan, name: &str, host: Option<std::net::IpAddr>) -> Vec<(String, String)> {
    let mut env = vec![("HOST".to_owned(), service_host(host).to_owned())];
    for (peer, port) in &plan.ports {
        let key = env_name(peer);
        let url = format!("http://localhost:{port}");
        env.push((format!("PASEO_SERVICE_{key}_PORT"), port.to_string()));
        env.push((format!("PASEO_SERVICE_{key}_URL"), url.clone()));
        if peer == name {
            env.push(("PASEO_PORT".to_owned(), port.to_string()));
            env.push(("PASEO_URL".to_owned(), url));
        }
    }
    env
}

impl WorkspaceUpdatePublisher {
    async fn script_changed(&self, w: &WorkspaceRecord) {
        self.publish_scripts(&w.workspace_id, &w.cwd);
        self.publish_agent_status(&w.workspace_id).await;
    }

    fn publish_scripts(&self, id: &str, cwd: &str) {
        self.publish_snapshot(id, self.inner.scripts.snapshot_at(id, cwd));
    }

    fn publish_snapshot(&self, id: &str, scripts: Vec<WorkspaceScript>) {
        let _ = self.inner.scripts.updates.send(ScriptStatusUpdatePayload {
            subscription_id: None,
            workspace_id: id.into(),
            scripts,
        });
    }
}

impl WorkspaceService {
    pub(crate) fn tunnels(&self) -> &TunnelService {
        &self.inner.scripts.tunnels
    }

    pub(crate) fn configure_tunnels(&self, providers: Vec<Arc<dyn TunnelProvider>>) {
        let weak = Arc::downgrade(&self.inner);
        self.tunnels().configure(
            providers,
            Arc::new(move |exposure: &TunnelExposure| {
                let Some((id, name)) = exposure
                    .id
                    .strip_prefix("service:")
                    .and_then(|s| s.split_once(':'))
                else {
                    return;
                };
                let Some(inner) = weak.upgrade() else { return };
                let cwd = inner
                    .scripts
                    .state()
                    .workspaces
                    .get(id)
                    .and_then(|m| m.get(name))
                    .and_then(|r| r.service.as_ref().map(|s| s.cwd.clone()));
                if let Some(cwd) = cwd {
                    // Capture this transition before a provider can report its next one.
                    let publisher = WorkspaceUpdatePublisher { inner };
                    publisher.publish_scripts(id, &cwd);
                    let id = id.to_owned();
                    tokio::spawn(async move {
                        publisher.publish_agent_status(&id).await;
                    });
                }
            }),
        );
    }

    pub(crate) async fn handle_workspace_script_tunnel_open(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptTunnelOpenRequestPayload,
    ) {
        let (_, permissions) = ctx.host_identity();
        let payload = self
            .tunnel_response(
                request.request_id,
                request.workspace_id,
                request.script_name,
                Some(request.provider_id),
                Some(&permissions),
            )
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptTunnelOpenResponse { payload })
            .await;
    }

    pub(crate) async fn handle_workspace_script_tunnel_close(
        &self,
        ctx: &SessionContext,
        request: WorkspaceScriptTunnelCloseRequestPayload,
    ) {
        let payload = self
            .tunnel_response(
                request.request_id,
                request.workspace_id,
                request.script_name,
                None,
                None,
            )
            .await;
        ctx.send_session(SessionOutboundMessage::WorkspaceScriptTunnelCloseResponse { payload })
            .await;
    }

    async fn tunnel_response(
        &self,
        request_id: String,
        workspace_id: String,
        script_name: String,
        provider: Option<String>,
        permissions: Option<&[DaemonPermission]>,
    ) -> Box<WorkspaceScriptTunnelResponsePayload> {
        let result = self
            .change_tunnel(
                &request_id,
                &workspace_id,
                &script_name,
                provider,
                permissions,
            )
            .await;
        let (script, error) = match result {
            Ok(script) => (OptionalNullable::Value(script), None),
            Err(message) => (OptionalNullable::Null, Some(message)),
        };
        Box::new(WorkspaceScriptTunnelResponsePayload {
            request_id,
            workspace_id,
            script_name: Some(script_name),
            scripts: None,
            script,
            error: error.into(),
        })
    }

    async fn change_tunnel(
        &self,
        request_id: &str,
        id: &str,
        name: &str,
        provider: Option<String>,
        permissions: Option<&[DaemonPermission]>,
    ) -> Result<WorkspaceScript, String> {
        let w = self.script_workspace(id).await?;
        let exposure_id = service_id(id, name);
        if let Some(provider_id) = provider {
            let not_running = || format!("Service '{name}' is not running");
            let (port, stop) = self
                .inner
                .scripts
                .state()
                .workspaces
                .get(id)
                .and_then(|m| m.get(name))
                .and_then(|r| Some((r.service.as_ref()?.port, r.stop.clone()?)))
                .ok_or_else(not_running)?;
            let host = script_health::loopback_host(port).await.ok_or_else(|| {
                format!("Service '{name}' is not accepting connections on port {port}")
            })?;
            if stop.is_closed() || *stop.borrow() {
                return Err(not_running());
            }
            let request = TunnelExposureOpenRequestPayload {
                request_id: request_id.into(),
                provider_id,
                id: Some(exposure_id),
                host: host.into(),
                port,
                label: Some(name.into()),
                slug: Some(self.service_slug(&w, name)),
            };
            let result = match permissions {
                Some(permissions) => self.tunnels().open_for(request, permissions).await,
                None => self.tunnels().open(request).await,
            };
            result.map_err(|e| e.message)?;
        } else {
            self.tunnels().close(&exposure_id).await;
        }
        self.inner
            .scripts
            .snapshot(&w)
            .into_iter()
            .find(|s| s.script_name == name)
            .ok_or_else(|| format!("Script '{name}' did not produce a status record"))
    }

    fn service_slug(&self, w: &WorkspaceRecord, name: &str) -> String {
        let snapshot = self.inner.git.cached(&w.cwd);
        let branch = snapshot
            .as_ref()
            .and_then(|s| s.current_branch())
            .or(w.branch.as_deref());
        let remote = snapshot
            .as_ref()
            .and_then(|s| s.git_runtime())
            .and_then(|git| git.remote_url.into_option())
            .and_then(|url| super::remote::parse_git_remote_location(&url))
            .filter(|r| matches!(r.host.as_str(), "github.com" | "ssh.github.com"));
        let source = remote
            .as_ref()
            .and_then(|r| r.path.rsplit('/').next())
            .or_else(|| Path::new(&w.cwd).file_name()?.to_str())
            .unwrap_or_default();
        tunnel_slug(
            name,
            branch,
            &paseo_core::workspace_provisioning::slugify(source),
        )
    }

    pub(crate) fn register_script_source(&self, ctx: &SessionContext) {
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
                if !ctx.has_any_permission(&[DaemonPermission::WorkspaceRead]) {
                    continue;
                }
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
        let scripts = &self.inner.scripts;
        // Serialize starts with exits in this workspace only. Recheck archival
        // after waiting for another start and before committing the plan.
        let _gate = scripts.gates.lock(id.to_owned()).await;
        let w = self.execution_workspace(id).await?;
        if let Some(source) = &w.untrusted_source {
            let noun = if source.forge == "gitlab" { "MR" } else { "PR" };
            return Err(format!(
                "Scripts are blocked for {noun} #{} from {}. Run setup to allow them.",
                source.number, source.head_repository
            ));
        }
        let config = load_paseo_config(Path::new(&w.cwd))
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let c = config
            .scripts
            .get(name)
            .ok_or_else(|| format!("Script '{name}' is not configured in paseo.json"))?;
        let root = w.worktree_root.as_deref().unwrap_or(&w.cwd);
        let source = w.main_repo_root.as_deref().unwrap_or(root);
        let cwd = w.cwd.clone();
        let live_branch =
            tokio::task::spawn_blocking(move || super::worktree::current_branch(Path::new(&cwd)))
                .await
                .map_err(|e| e.to_string())?
                .ok()
                .flatten();
        let branch = live_branch
            .as_deref()
            .or(w.branch.as_deref())
            .unwrap_or_default();
        let mut extra_env = vec![
            ("PASEO_SOURCE_CHECKOUT_PATH".to_owned(), source.to_owned()),
            ("PASEO_ROOT_PATH".to_owned(), source.to_owned()),
            ("PASEO_WORKTREE_PATH".to_owned(), root.to_owned()),
            ("PASEO_BRANCH_NAME".to_owned(), branch.to_owned()),
        ];
        let port = match worktree_port(Path::new(root)) {
            Some(p) => p,
            None => free_port()?,
        };
        extra_env.push(("PASEO_WORKTREE_PORT".to_owned(), port.to_string()));
        let previous = {
            let mut state = scripts.state();
            if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
                return Err("Workspace is closing".into());
            }
            if let Some(r) = state
                .workspaces
                .get(id)
                .and_then(|m| m.get(name))
                .filter(|r| r.stop.is_some())
            {
                return Ok(scripts.project(id, name, c, Some(r)));
            }
            c.service
                .then(|| state.plans.entry(id.into()).or_default().clone())
        };
        let plan = if let Some(previous) = previous {
            let daemon = paseo_core::read_persisted_config(&self.inner.paseo_home, false)
                .map_err(|e| e.to_string())?;
            let allocator = Allocator {
                #[cfg(test)]
                available_port: None,
                policy: config
                    .worktree
                    .service_ports
                    .as_ref()
                    .or_else(|| daemon.worktrees.as_ref()?.service_ports.as_ref()),
                cwd: &w.cwd,
                workspace_id: id,
                branch,
            };
            let plan = scripts.registry.plan(previous, &config, &allocator).await?;
            extra_env.extend(service_env(&plan, name, self.inner.bound_host));
            Some(plan)
        } else {
            None
        };
        {
            let state = scripts.state();
            if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
                return Err("Workspace is closing".into());
            }
            if plan.is_some() && !state.plans.contains_key(id) {
                return Err(format!(
                    "Workspace service port plan was released while being created for '{id}'"
                ));
            }
        }
        let session = self
            .terminals()
            .create(crate::services::terminal::CreateTerminal {
                cwd: w.cwd.clone(),
                workspace_id: id.to_owned(),
                source: "script",
                input: Some(c.command.clone()),
                name: Some(name.to_owned()),
                command: Some("bash".to_owned()),
                args: vec!["-c".to_owned(), c.command.clone()],
                size: None,
                default_colors: None,
                initial_palette_owner: None,
                is_script: true,
                extra_env,
                remove_env: vec!["BASH_ENV".to_owned()],
            })
            .await?;
        let reject = {
            let state = scripts.state();
            if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
                Some("Workspace is closing".to_owned())
            } else if plan.is_some() && !state.plans.contains_key(id) {
                Some(format!(
                    "Workspace service port plan was released while being created for '{id}'"
                ))
            } else {
                None
            }
        };
        if let Some(err) = reject {
            session.kill_and_wait().await;
            return Err(err);
        }
        let mut state = scripts.state();
        let service_port = plan.map(|mut plan| {
            plan.running.insert(name.into());
            let port = plan.ports[name];
            state.plans.insert(id.into(), plan);
            port
        });
        if service_port.is_some() {
            state.monitor.get_or_insert_with(|| {
                script_health::start(Arc::downgrade(&self.inner), Default::default())
            });
        }
        let entries = state.workspaces.entry(id.into()).or_default();
        let pid = session.pid();
        let terminal_id = session.id.clone();
        let (cancel, mut stop) = watch::channel(false);
        let r = entries.entry(name.into()).or_default();
        r.service = service_port.and_then(|port| script_health::Service::new(port, w.cwd.clone()));
        r.stop = Some(cancel);
        r.terminal_id = Some(terminal_id);
        r.exit_code = None;
        let script = self.inner.scripts.project(id, name, c, Some(r));
        let publisher = self.update_publisher();
        let name = name.to_owned();
        let mut exited = session.wait_exited();
        tokio::spawn(async move {
            publisher.script_changed(&w).await;
            let stopped = tokio::select! {
                _ = exited.wait_for(|done| *done) => false,
                _ = stop.changed() => true,
            };
            if stopped {
                session.kill_and_wait().await;
            }
            // A shell can exit with background jobs still in its process group.
            #[cfg(unix)]
            if let Some(pid) = pid.filter(|_| !session.is_released()) {
                let _ = Command::new("/bin/kill")
                    .arg("-KILL")
                    .arg(format!("-{pid}"))
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
            publisher
                .inner
                .scripts
                .tunnels
                .close(&service_id(&w.workspace_id, &name))
                .await;
            {
                let scripts = &publisher.inner.scripts;
                let _gate = scripts.gates.lock(w.workspace_id.clone()).await;
                let mut state = scripts.state();
                if service_port.is_some()
                    && let Some(plan) = state.plans.get_mut(&w.workspace_id)
                {
                    plan.release(&name);
                }
                let r = state
                    .workspaces
                    .get_mut(&w.workspace_id)
                    .unwrap()
                    .get_mut(&name)
                    .unwrap();
                r.stop = None;
                r.service = None;
                r.terminal_id = None;
                r.exit_code = session.exit_code();
            }
            publisher.script_changed(&w).await;
        });
        Ok(script)
    }
}

impl WorkspaceService {
    pub(in crate::services) async fn tool_scripts(
        &self,
        id: &str,
    ) -> Result<Vec<WorkspaceScript>, String> {
        Ok(self
            .inner
            .scripts
            .snapshot(&self.script_workspace(id).await?))
    }

    pub(in crate::services) async fn tool_change_script(
        &self,
        id: &str,
        name: &str,
        start: bool,
    ) -> Result<WorkspaceScript, String> {
        if start {
            self.start_script(id, name).await
        } else {
            self.stop_script(id, name).await
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn service_host_selection() {
        assert_eq!(super::service_host(None), "127.0.0.1");
        for host in ["127.0.0.1", "127.0.0.2", "::1"] {
            assert_eq!(
                super::service_host(Some(host.parse().unwrap())),
                "127.0.0.1"
            );
        }
        assert_eq!(
            super::service_host(Some("0.0.0.0".parse().unwrap())),
            "0.0.0.0"
        );
    }
}

#[cfg(test)]
mod tunnels {
    use super::tunnel_slug;

    #[test]
    fn service_slug_normalizes_labels_and_omits_default_branches() {
        assert_eq!(
            tunnel_slug("Wéb ＡＰＩ", Some("feat/one_two"), "Demo"),
            "web-api--feat-one-two--demo"
        );
        for branch in [None, Some(" "), Some("main"), Some(" master ")] {
            assert_eq!(tunnel_slug("!", branch, "Demo"), "untitled--demo");
        }
    }

    #[test]
    fn service_slug_hashes_the_full_name_and_trims_the_cut_separator() {
        let name = "a".repeat(52);
        assert_eq!(
            tunnel_slug(&name, Some("feature"), "project"),
            format!("{name}--ebd39c12")
        );
    }
}
