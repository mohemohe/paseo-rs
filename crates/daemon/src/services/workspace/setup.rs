use super::{SessionContext, WorkspaceService, WorkspaceUpdatePublisher};
use crate::services::access::grant::Needs;
use crate::services::plugin::{caller, lifecycle};
use crate::services::terminal::CreateTerminal;
use paseo_core::{
    atomic_file::write_json_file_atomic,
    paseo_config::load_paseo_config,
    registry::{UntrustedWorkspaceSource, WorkspaceKind, WorkspaceRecord, WorkspaceRegistry},
    workspace_provisioning::has_paseo_worktree_metadata_in_git_dir,
};
use paseo_protocol::{
    SessionEventSubscription, SessionOutboundMessage, SetupCommandStatus,
    WorkspaceSetupProgressPayload, WorkspaceSetupRunRequestPayload,
    WorkspaceSetupRunResponsePayload, WorkspaceSetupSnapshot, WorkspaceSetupStatus as Status,
    WorkspaceSetupStatusRequestPayload, WorkspaceSetupStatusResponsePayload,
    WorkspaceSetupSubscribeRequestPayload, WorkspaceSetupSubscribeResponsePayload,
    WorktreeSetupCommandSnapshot, WorktreeSetupDetail, WorktreeSetupKind,
};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    net::TcpListener,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{broadcast, oneshot, watch},
};

type Update = Arc<WorkspaceSetupProgressPayload>;

#[derive(Clone, Copy, Default)]
struct SetupCapabilities {
    observation: bool,
    blocked: bool,
}

struct RunningSetup {
    checkout: String,
    cancel: watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    snapshots: HashMap<String, Update>,
    sources: HashMap<u64, SetupCapabilities>,
    runs: HashMap<String, RunningSetup>,
    shutdown: bool,
}

pub(super) struct Setups {
    state: Mutex<State>,
    updates: broadcast::Sender<Update>,
}

impl Default for Setups {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            updates: broadcast::channel(64).0,
        }
    }
}

fn summary(snapshot: &WorkspaceSetupSnapshot) -> Option<&'static str> {
    match snapshot.status {
        Status::Failed => Some("failed"),
        Status::Blocked => Some("blocked"),
        _ if snapshot.detail.commands.is_empty() => None,
        Status::Running => Some("running"),
        Status::Completed => Some("completed"),
    }
}

impl Setups {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("setup state poisoned")
    }
    pub(super) fn status(&self, workspace: &WorkspaceRecord) -> Option<String> {
        if workspace.untrusted_source.is_some() {
            return Some("blocked".into());
        }
        let id = &workspace.workspace_id;
        self.state()
            .snapshots
            .get(id)
            .and_then(|v| summary(&v.snapshot))
            .map(str::to_owned)
    }
    async fn publish(
        &self,
        publisher: &WorkspaceUpdatePublisher,
        id: &str,
        snapshot: &WorkspaceSetupSnapshot,
    ) {
        let update = Arc::new(WorkspaceSetupProgressPayload {
            workspace_id: id.to_owned(),
            snapshot: snapshot.clone(),
            subscription_id: None,
        });
        let changed = {
            let mut state = self.state();
            let previous = state.snapshots.insert(id.to_owned(), update.clone());
            let _ = self.updates.send(update);
            previous.as_ref().and_then(|old| summary(&old.snapshot)) != summary(snapshot)
        };
        if changed {
            publisher.publish_agent_status(id).await;
        }
    }
    pub(super) async fn stop(&self, id: &str) {
        let run = self.state().runs.get(id).map(|run| run.cancel.clone());
        if let Some(run) = run {
            run.send_replace(true);
            run.closed().await;
        }
    }
}

fn project_snapshot(snapshot: &mut WorkspaceSetupSnapshot, blocked_supported: bool) {
    if !blocked_supported && snapshot.status == Status::Blocked {
        snapshot.status = Status::Failed;
        snapshot.error = Some("Workspace setup is blocked pending approval of code from a fork pull request. Update Paseo to review and run setup.".to_owned()).into();
    }
}

fn progress(
    update: &Update,
    subscription_id: Option<String>,
    blocked_supported: bool,
) -> SessionOutboundMessage {
    let mut payload = Box::new((**update).clone());
    project_snapshot(&mut payload.snapshot, blocked_supported);
    payload.subscription_id = subscription_id;
    SessionOutboundMessage::WorkspaceSetupProgress { payload }
}

fn checkout(workspace: &WorkspaceRecord) -> &str {
    workspace.worktree_root.as_deref().unwrap_or(&workspace.cwd)
}

pub(super) fn skipped_reason(workspace: &WorkspaceRecord) -> Option<String> {
    let source = workspace.untrusted_source.as_ref()?;
    let noun = if source.forge == "gitlab" { "MR" } else { "PR" };
    Some(format!(
        "Scripts are blocked for {noun} #{} from {}. Run setup to allow them.",
        source.number, source.head_repository
    ))
}

fn initial_snapshot(workspace: &WorkspaceRecord) -> WorkspaceSetupSnapshot {
    let blocked_source = workspace.untrusted_source.as_ref().map(|source| {
        paseo_protocol::WorkspaceSetupBlockedSource {
            kind: paseo_protocol::ChangeRequestKindLiteral,
            forge: source.forge.clone(),
            number: paseo_protocol::PositiveU64(source.number),
            head_repository: source.head_repository.clone(),
        }
    });
    WorkspaceSetupSnapshot {
        status: if blocked_source.is_some() {
            Status::Blocked
        } else {
            Status::Running
        },
        error: None.into(),
        blocked_source,
        detail: WorktreeSetupDetail {
            kind: WorktreeSetupKind,
            worktree_path: checkout(workspace).to_owned(),
            branch_name: workspace.branch.clone().unwrap_or_default(),
            log: String::new(),
            commands: vec![],
            truncated: None,
        },
    }
}

impl WorkspaceService {
    pub(super) async fn execution_workspace(&self, id: &str) -> Result<WorkspaceRecord, String> {
        let registry = self.inner.workspaces.clone();
        let key = id.to_owned();
        caller::spawn_blocking(move || {
            let Some(mut record) = registry
                .get(&key)?
                .filter(|w| w.archived_at.as_option().is_none())
            else {
                return Ok::<_, io::Error>(None);
            };
            record.untrusted_source = checkout_distrust(&registry, &record)?;
            Ok(Some(record))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Workspace not found: {id}"))
    }

    async fn blocked_fallback(&self, id: &str) -> Option<WorkspaceSetupSnapshot> {
        if self.inner.setups.state().snapshots.contains_key(id) {
            return None;
        }
        let record = self.execution_workspace(id).await.ok()?;
        record.untrusted_source.as_ref()?;
        Some(initial_snapshot(&record))
    }

    fn setup_capabilities(&self, ctx: &SessionContext) -> SetupCapabilities {
        self.inner
            .setups
            .state()
            .sources
            .get(&ctx.connection_id())
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn register_setup_source(
        &self,
        ctx: &SessionContext,
        observation: bool,
        blocked: bool,
    ) {
        let mut disconnect = ctx.disconnect_watch();
        let id = ctx.connection_id();
        let inner = Arc::downgrade(&self.inner);
        self.inner.setups.state().sources.insert(
            id,
            SetupCapabilities {
                observation,
                blocked,
            },
        );
        let mut closed = disconnect.clone();
        caller::spawn(async move {
            let _ = closed.wait_for(|closed| *closed).await;
            if let Some(inner) = inner.upgrade() {
                inner.setups.state().sources.remove(&id);
            }
        });
        if observation {
            return;
        }
        let ctx = ctx.clone();
        let mut updates = self.inner.setups.updates.subscribe();
        caller::spawn(async move {
            loop {
                let update = tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => break,
                    result = updates.recv() => match result {
                        Ok(update) => update,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                };
                if !ctx.has_any_permission(&[paseo_protocol::DaemonPermission::WorkspaceRead]) {
                    continue;
                }
                let deliveries =
                    ctx.event_deliveries(SessionEventSubscription::WorkspaceSetupProgress);
                if deliveries.is_empty() && !ctx.owned_subscriptions() {
                    ctx.send_session(progress(&update, None, blocked)).await;
                }
                for (outbound, id) in deliveries {
                    outbound
                        .send_session(progress(&update, ctx.owned_frame_tag(&id), blocked))
                        .await;
                }
            }
        });
    }

    pub(crate) async fn shutdown_setups(&self) {
        let runs = {
            let mut state = self.inner.setups.state();
            state.shutdown = true;
            state
                .runs
                .values()
                .map(|run| run.cancel.clone())
                .collect::<Vec<_>>()
        };
        for run in &runs {
            run.send_replace(true);
        }
        for run in runs {
            run.closed().await;
        }
    }

    pub(crate) async fn handle_workspace_setup_status(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupStatusRequestPayload,
    ) {
        let fallback = self.blocked_fallback(&request.workspace_id).await;
        let mut snapshot = self
            .inner
            .setups
            .state()
            .snapshots
            .get(&request.workspace_id)
            .map(|v| v.snapshot.clone())
            .or(fallback);
        if let Some(snapshot) = &mut snapshot {
            project_snapshot(snapshot, self.setup_capabilities(ctx).blocked);
        }
        ctx.send_session(SessionOutboundMessage::WorkspaceSetupStatusResponse {
            payload: Box::new(WorkspaceSetupStatusResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                snapshot: snapshot.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_workspace_setup_subscribe(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupSubscribeRequestPayload,
    ) {
        let caps = self.setup_capabilities(ctx);
        let supported = ctx.owned_subscriptions() && caps.observation;
        let ids = match ctx
            .begin_subscription(&request.request_id, None)
            .and_then(|ids| {
                supported
                    .then_some(ids)
                    .ok_or("Workspace setup observation requires owned subscriptions")
            }) {
            Ok(ids) => ids,
            Err(error) => {
                ctx.send_handler_error(
                    request.request_id,
                    "workspace.setup.subscribe.request",
                    error,
                )
                .await;
                return;
            }
        };
        let id = request.workspace_id.clone();
        let fallback = self.blocked_fallback(&id).await;
        let (snapshot, mut updates) = {
            let state = self.inner.setups.state();
            (
                state
                    .snapshots
                    .get(&id)
                    .map(|v| v.snapshot.clone())
                    .or(fallback),
                self.inner.setups.updates.subscribe(),
            )
        };
        let outbound = ctx.subscription_outbound(&ids.id);
        let subscription_id = ids.response_id.clone();
        let tag = subscription_id.clone();
        let mut disconnect = ctx.disconnect_watch();
        let (start, ready) = oneshot::channel();
        let inner = Arc::downgrade(&self.inner);
        let task = caller::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            loop {
                let update = tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => break,
                    result = updates.recv() => match result {
                        Ok(update) if update.workspace_id == id => update,
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let Some(inner) = inner.upgrade() else { break };
                            let state = inner.setups.state();
                            updates = inner.setups.updates.subscribe();
                            let Some(current) = state.snapshots.get(&id) else { continue };
                            current.clone()
                        }
                        Err(_) => break,
                    }
                };
                if !outbound
                    .send_session(progress(&update, Some(tag.clone()), caps.blocked))
                    .await
                {
                    break;
                }
            }
        });
        let id = &request.workspace_id;
        let place =
            serde_json::json!({"type": "workspace.setup.subscribe.request", "workspaceId": id});
        let owner = ids.id.clone();
        for release in ctx.register_subscription(
            &format!("workspace.setup:{}", request.workspace_id),
            ids,
            Box::new(move || {
                Box::pin(async move {
                    task.abort();
                    let _ = task.await;
                })
            }),
        ) {
            release().await;
        }
        ctx.hold_subscription_to(&owner, Needs::scope(place));
        if ctx
            .send_session(SessionOutboundMessage::WorkspaceSetupSubscribeResponse {
                payload: Box::new(WorkspaceSetupSubscribeResponsePayload {
                    request_id: request.request_id,
                    workspace_id: request.workspace_id,
                    subscription_id: Some(subscription_id),
                    snapshot: snapshot.into(),
                }),
            })
            .await
        {
            let _ = start.send(());
        }
    }

    pub(crate) async fn handle_workspace_setup_run(
        &self,
        ctx: &SessionContext,
        request: WorkspaceSetupRunRequestPayload,
    ) {
        let error = self.start_setup(&request.workspace_id, true).await.err();
        ctx.send_session(SessionOutboundMessage::WorkspaceSetupRunResponse {
            payload: Box::new(WorkspaceSetupRunResponsePayload {
                request_id: request.request_id,
                workspace_id: request.workspace_id,
                started: error.is_none(),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(super) async fn start_setup(&self, id: &str, explicit: bool) -> Result<(), String> {
        let mut workspace = self.execution_workspace(id).await?;
        if workspace.kind != WorkspaceKind::Worktree || !workspace.is_paseo_owned_worktree {
            return Err(format!("Active Paseo worktree not found: {id}"));
        }
        if workspace.untrusted_source.is_some() && !explicit {
            self.inner
                .setups
                .publish(&self.update_publisher(), id, &initial_snapshot(&workspace))
                .await;
            return Ok(());
        }
        // Trusted retries must also wait until approval has reserved the checkout.
        let root = super::backing::checkout_identity(&workspace);
        let _guard = self.inner.base_branch_locks.lock(root.clone()).await;
        {
            let state = self.inner.setups.state();
            if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
                return Err("Workspace is closing".into());
            }
            if state.runs.contains_key(id) || state.runs.values().any(|run| run.checkout == root) {
                return Err("Workspace setup already running".into());
            }
        }
        let mut siblings = Vec::new();
        let mut cleared = Vec::new();
        if workspace.untrusted_source.is_some() {
            let path = checkout(&workspace).to_owned();
            let registry = self.inner.workspaces.clone();
            let key = id.to_owned();
            let approval =
                caller::spawn_blocking(move || approve_checkout(&registry, &key, Path::new(&path)))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            {
                let mut state = self.inner.setups.state();
                for key in &approval.cleared {
                    state.snapshots.remove(key);
                }
            }
            siblings = approval.active_siblings;
            workspace.untrusted_source = None;
            cleared = approval.cleared;
        }
        let (cancel, mut stop) = watch::channel(false);
        let mut state = self.inner.setups.state();
        if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
            return Err("Workspace is closing".into());
        }
        state.runs.insert(
            id.to_owned(),
            RunningSetup {
                checkout: root,
                cancel,
            },
        );
        let publisher = self.update_publisher();
        caller::spawn(async move {
            // Empty setup runs have no status transition to publish.
            for key in cleared {
                publisher.publish_agent_status(&key).await;
            }
            let id = &workspace.workspace_id;
            let run = SetupRun {
                publisher: &publisher,
                id,
                siblings,
            };
            let mut snapshot = initial_snapshot(&workspace);
            run.publish(&snapshot).await;
            let result = execute(&run, &workspace, &mut snapshot, &mut stop).await;
            snapshot.status = if result.is_ok() {
                Status::Completed
            } else {
                Status::Failed
            };
            let env = match result {
                Ok(env) => Some(env),
                Err(error) => {
                    snapshot.error = Some(error).into();
                    None
                }
            };
            run.publish(&snapshot).await;
            if let Some(env) = env {
                open_terminals(&publisher, &workspace, &env, &stop).await;
            }
            publisher.inner.setups.state().runs.remove(id);
        });
        Ok(())
    }
}

// A directory workspace can refer to a subdirectory of the same linked checkout.
fn checkout_distrust(
    registry: &WorkspaceRegistry,
    workspace: &WorkspaceRecord,
) -> io::Result<Option<UntrustedWorkspaceSource>> {
    if workspace.untrusted_source.is_some() {
        return Ok(workspace.untrusted_source.clone());
    }
    let cwd = Path::new(&workspace.cwd).canonicalize()?;
    let Some(root) = cwd.ancestors().find(|dir| dir.join(".git").exists()) else {
        return Ok(None);
    };
    if root.join(".git").is_file() {
        let admin = git_admin_dir(root)?;
        if let Some(metadata) =
            paseo_core::workspace_provisioning::read_paseo_worktree_metadata_in_git_dir(&admin)
            && !metadata["untrustedSource"].is_null()
        {
            let link = std::fs::read_to_string(admin.join("gitdir"))?;
            if admin.join(link.trim_end()).canonicalize()? != root.join(".git") {
                return Err(io::Error::other("Worktree registration mismatch"));
            }
            return Ok(Some(serde_json::from_value(
                metadata["untrustedSource"].clone(),
            )?));
        }
    }
    Ok(registry.list_active()?.into_iter().find_map(|record| {
        if record.untrusted_source.is_some()
            && Path::new(checkout(&record))
                .canonicalize()
                .is_ok_and(|path| path == root)
        {
            record.untrusted_source
        } else {
            None
        }
    }))
}

struct Approval {
    cleared: Vec<String>,
    active_siblings: Vec<String>,
}

impl Approval {
    fn new(owner: &str) -> Self {
        Self {
            cleared: vec![owner.to_owned()],
            active_siblings: Vec::new(),
        }
    }

    fn add_sibling(&mut self, id: String, archived: bool) {
        if !archived {
            self.active_siblings.push(id.clone());
        }
        self.cleared.push(id);
    }
}

fn approve_checkout(registry: &WorkspaceRegistry, id: &str, root: &Path) -> io::Result<Approval> {
    let records = registry.list_all()?;
    if !records.iter().any(|w| {
        w.workspace_id == id
            && w.archived_at.as_option().is_none()
            && Path::new(checkout(w)) == root
    }) {
        return Err(io::Error::other(format!("Workspace not found: {id}")));
    }
    let root = root.canonicalize()?;
    // Leave all registry gates intact if the durable metadata write fails.
    set_untrusted_source(&root, None)?;
    let mut approval = Approval::new(id);
    let now = super::iso8601_utc_now();
    for record in records {
        if record.untrusted_source.is_some()
            && (record.workspace_id == id
                || Path::new(checkout(&record))
                    .canonicalize()
                    .is_ok_and(|p| p == root))
        {
            registry.update_with(&record.workspace_id, |w| {
                w.untrusted_source = None;
                w.updated_at = now.clone();
            })?;
            if record.workspace_id != id {
                approval.add_sibling(
                    record.workspace_id,
                    record.archived_at.as_option().is_some(),
                );
            }
        }
    }
    Ok(approval)
}

pub(super) fn set_untrusted_source(
    root: &Path,
    source: Option<&UntrustedWorkspaceSource>,
) -> io::Result<()> {
    let path = git_admin_dir(root)?.join("paseo/worktree.json");
    let mut metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let object = metadata
        .as_object_mut()
        .ok_or_else(|| io::Error::other("Invalid worktree metadata"))?;
    if let Some(source) = source {
        object.insert("untrustedSource".into(), serde_json::to_value(source)?);
    } else if object.remove("untrustedSource").is_none() {
        return Ok(());
    }
    write_json_file_atomic(&path, &metadata)
}

fn git_admin_dir(root: &Path) -> io::Result<std::path::PathBuf> {
    let git = std::fs::read_to_string(root.join(".git"))?;
    let dir = root.join(
        git.trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| io::Error::other("Invalid worktree gitdir"))?
            .trim(),
    );
    Ok(dir)
}

// Keep the port with the Git worktree, including across daemon restarts.
fn runtime_port(root: &Path) -> io::Result<u16> {
    let dir = git_admin_dir(root)?;
    let path = dir.join("paseo/worktree.json");
    let mut metadata = if has_paseo_worktree_metadata_in_git_dir(&dir) {
        Some(serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&path)?,
        )?)
    } else {
        None
    };
    let existing = metadata
        .as_ref()
        .and_then(|m| m["runtime"]["worktreePort"].as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0);
    let listener =
        TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, existing.unwrap_or_default()))?;
    let port = listener.local_addr()?.port();
    if existing.is_none()
        && let Some(value) = metadata.as_mut()
    {
        value["version"] = 2.into();
        value["runtime"] = serde_json::json!({"worktreePort":port});
        write_json_file_atomic(&path, value)?;
    }
    Ok(port)
}

struct SetupRun<'a> {
    publisher: &'a WorkspaceUpdatePublisher,
    id: &'a str,
    siblings: Vec<String>,
}

impl SetupRun<'_> {
    async fn publish(&self, snapshot: &WorkspaceSetupSnapshot) {
        for id in std::iter::once(self.id).chain(self.siblings.iter().map(String::as_str)) {
            self.publisher
                .inner
                .setups
                .publish(self.publisher, id, snapshot)
                .await;
        }
    }
}

/// Returns the environment of the worktree.
async fn execute(
    run: &SetupRun<'_>,
    workspace: &WorkspaceRecord,
    snapshot: &mut WorkspaceSetupSnapshot,
    stop: &mut watch::Receiver<bool>,
) -> Result<BTreeMap<String, String>, String> {
    let root = snapshot.detail.worktree_path.clone();
    let cwd = workspace.cwd.clone();
    let guard = run
        .publisher
        .inner
        .base_branch_locks
        .lock(root.clone())
        .await;
    let (commands, port) = caller::spawn_blocking(move || {
        let _guard = guard;
        let config = load_paseo_config(Path::new(&cwd))
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let port = runtime_port(Path::new(&root)).map_err(|e| e.to_string())?;
        Ok::<_, String>((config.worktree.setup, port))
    })
    .await
    .map_err(|e| e.to_string())??;
    let source = workspace
        .main_repo_root
        .as_deref()
        .ok_or("Missing worktree source")?;
    let env = BTreeMap::from([
        ("PASEO_SOURCE_CHECKOUT_PATH".to_owned(), source.to_owned()),
        ("PASEO_ROOT_PATH".to_owned(), source.to_owned()),
        (
            "PASEO_WORKTREE_PATH".to_owned(),
            snapshot.detail.worktree_path.clone(),
        ),
        (
            "PASEO_BRANCH_NAME".to_owned(),
            snapshot.detail.branch_name.clone(),
        ),
        ("PASEO_WORKTREE_PORT".to_owned(), port.to_string()),
    ]);
    run.publisher
        .inner
        .terminals
        .register_directory_env(&workspace.cwd, env.clone());
    for (index, command) in commands.into_iter().enumerate() {
        if *stop.borrow() {
            return Err("Setup cancelled".into());
        }
        let home = run.publisher.inner.paseo_home.clone();
        let (id, cwd, line, env) = (
            workspace.workspace_id.clone(),
            workspace.cwd.clone(),
            command.clone(),
            env.clone(),
        );
        let hook = caller::spawn_blocking(move || {
            let launch = lifecycle::CommandLaunch {
                workspace_id: &id,
                cwd: &cwd,
                purpose: "setup",
                command: &line,
                env,
            };
            lifecycle::before_command_run(&home, launch, None)
        });
        let launch = tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return Err("Setup cancelled".into()),
            launch = hook => launch
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("Worktree setup command refused: {command}\n{e}"))?,
        };
        let (program, args) = launch.command("bash", &["-c", &command]);
        let mut shell = Command::new(program);
        paseo_core::bounded_command::configure_background_command(shell.as_std_mut());
        shell
            .args(args)
            .current_dir(&workspace.cwd)
            .envs(&launch.env)
            .env_remove("BASH_ENV")
            .env_remove("PASEO_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        shell.process_group(0);
        snapshot.detail.commands.push(WorktreeSetupCommandSnapshot {
            index: index as u64 + 1,
            command,
            cwd: workspace.cwd.clone(),
            log: String::new(),
            status: SetupCommandStatus::Running,
            exit_code: None.into(),
            duration_ms: None,
        });
        run.publish(snapshot).await;
        let start = Instant::now();
        let result = run_command(shell, run, snapshot, stop).await;
        let entry = &mut snapshot.detail.commands[index];
        entry.duration_ms = Some(start.elapsed().as_millis() as f64);
        entry.exit_code = Some(f64::from(*result.as_ref().unwrap_or(&1))).into();
        if !matches!(result, Ok(0)) {
            entry.status = SetupCommandStatus::Failed;
            let message = result.err().unwrap_or_else(|| entry.log.clone());
            let error = format!(
                "Worktree setup command failed: {}\n{}",
                entry.command, message
            );
            run.publish(snapshot).await;
            return Err(error.trim().to_owned());
        }
        entry.status = SetupCommandStatus::Completed;
        run.publish(snapshot).await;
    }
    Ok(env)
}

/// Opens the terminals of the worktree's `paseo.json` and types their commands (upstream
/// `runWorktreeAutoTerminals`).
async fn open_terminals(
    publisher: &WorkspaceUpdatePublisher,
    workspace: &WorkspaceRecord,
    env: &BTreeMap<String, String>,
    stop: &watch::Receiver<bool>,
) {
    // Read now: setup may have written the file.
    let cwd = workspace.cwd.clone();
    let config = caller::spawn_blocking(move || load_paseo_config(Path::new(&cwd))).await;
    let terminals = match config {
        Ok(Ok(config)) => config.unwrap_or_default().worktree.terminals,
        error => {
            tracing::warn!(workspace_id = %workspace.workspace_id, ?error, "Failed to read the worktree terminals");
            return;
        }
    };
    let service = &publisher.inner.terminals;
    let open = terminals.into_iter().map(|terminal| async move {
        let session = service
            .create(CreateTerminal {
                cwd: workspace.cwd.clone(),
                workspace_id: workspace.workspace_id.clone(),
                source: "worktree",
                input: Some(terminal.command.clone()),
                name: terminal.name,
                command: None,
                args: Vec::new(),
                size: None,
                default_colors: None,
                initial_palette_owner: None,
                is_script: false,
                extra_env: env.clone().into_iter().collect(),
                remove_env: Vec::new(),
            })
            .await;
        match session {
            Ok(session) => {
                let mut stop = stop.clone();
                tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => {}
                    () = session.wait_output(Duration::from_millis(1_500)) => {
                        session.write_input(format!("{}\r", terminal.command).as_bytes());
                    }
                }
            }
            Err(error) => tracing::warn!(
                workspace_id = %workspace.workspace_id,
                command = %terminal.command,
                %error,
                "Failed to open a worktree terminal"
            ),
        }
    });
    if !*stop.borrow() {
        futures_util::future::join_all(open).await;
    }
}

async fn run_command(
    mut shell: Command,
    run: &SetupRun<'_>,
    snapshot: &mut WorkspaceSetupSnapshot,
    stop: &mut watch::Receiver<bool>,
) -> Result<i32, String> {
    let mut child = shell.spawn().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let pid = child.id().expect("new child");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut out_open, mut err_open) = (true, true);
    loop {
        let bytes = tokio::select! {
            _ = stop.changed() => {
                // The shell and its descendants share a dedicated process group.
                #[cfg(unix)]
                let _ = Command::new("/bin/kill")
                    .arg("-KILL").arg(format!("-{pid}")).status().await;
                let _ = child.kill().await;
                return Err("Setup cancelled".into());
            }
            result = stdout.read(&mut out), if out_open => {
                let n = result.map_err(|e| e.to_string())?;
                out_open = n != 0;
                &out[..n]
            }
            result = stderr.read(&mut err), if err_open => {
                let n = result.map_err(|e| e.to_string())?;
                err_open = n != 0;
                &err[..n]
            }
            status = child.wait(), if !out_open && !err_open => {
                return status.map(|s| s.code().unwrap_or(1)).map_err(|e| e.to_string());
            }
        };
        if bytes.is_empty() {
            continue;
        }
        let log = &mut snapshot
            .detail
            .commands
            .last_mut()
            .expect("current command")
            .log;
        log.push_str(&String::from_utf8_lossy(bytes));
        const LIMIT: usize = 64 * 1024;
        const MARKER: &str = "\n...<output truncated in the middle>...\n";
        if log.len() > LIMIT {
            let half = (LIMIT - MARKER.len()) / 2;
            log.replace_range(
                log.floor_char_boundary(half)..log.ceil_char_boundary(log.len() - half),
                MARKER,
            );
            snapshot.detail.truncated = Some(true);
        }
        run.publish(snapshot).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_siblings_are_cleared_but_receive_no_progress() {
        let mut approval = Approval::new("owner");
        approval.add_sibling("active".into(), false);
        approval.add_sibling("archived".into(), true);
        assert_eq!(approval.cleared, ["owner", "active", "archived"]);
        assert_eq!(approval.active_siblings, ["active"]);
    }

    #[test]
    fn legacy_progress_preserves_cached_snapshot_and_owned_tag() {
        let update: Update = Arc::new(serde_json::from_value(serde_json::json!({
            "workspaceId":"ws", "status":"blocked", "error":null,
            "blockedSource":{"kind":"change_request","forge":"github","number":7,"headRepository":"Dev/widgets"},
            "detail":{"type":"worktree_setup","worktreePath":"repo","branchName":"feature","log":"log","commands":[]}
        })).unwrap());
        let original = update.snapshot.clone();
        let SessionOutboundMessage::WorkspaceSetupProgress { payload } =
            progress(&update, Some("tag".into()), false)
        else {
            unreachable!()
        };
        assert_eq!(payload.subscription_id.as_deref(), Some("tag"));
        assert_eq!(payload.snapshot.status, Status::Failed);
        assert_eq!(payload.snapshot.blocked_source, original.blocked_source);
        assert_eq!(payload.snapshot.detail, original.detail);
        assert_eq!(update.snapshot, original);
        let mut failed = payload.snapshot;
        failed.error = Some("command failed".into()).into();
        let expected = failed.clone();
        project_snapshot(&mut failed, false);
        assert_eq!(failed, expected);
    }
}
