use super::{SessionContext, WorkspaceService, WorkspaceUpdatePublisher};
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
    collections::{HashMap, HashSet},
    io,
    net::TcpListener,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{broadcast, oneshot, watch},
};

type Update = Arc<WorkspaceSetupProgressPayload>;

#[derive(Default)]
struct State {
    snapshots: HashMap<String, Update>,
    observers: HashSet<u64>,
    runs: HashMap<String, watch::Sender<bool>>,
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
        let run = self.state().runs.get(id).cloned();
        if let Some(run) = run {
            run.send_replace(true);
            run.closed().await;
        }
    }
}

fn progress(update: &Update, subscription_id: Option<String>) -> SessionOutboundMessage {
    let mut payload = Box::new((**update).clone());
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
        tokio::task::spawn_blocking(move || {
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

    pub(crate) fn register_setup_source(&self, ctx: &SessionContext, observation: bool) {
        let mut disconnect = ctx.disconnect_watch();
        if observation {
            let id = ctx.connection_id();
            let inner = Arc::downgrade(&self.inner);
            self.inner.setups.state().observers.insert(id);
            tokio::spawn(async move {
                let _ = disconnect.wait_for(|closed| *closed).await;
                if let Some(inner) = inner.upgrade() {
                    inner.setups.state().observers.remove(&id);
                }
            });
            return;
        }
        if !ctx.has_any_permission(&[paseo_protocol::DaemonPermission::WorkspaceRead]) {
            return;
        }
        let ctx = ctx.clone();
        let mut updates = self.inner.setups.updates.subscribe();
        tokio::spawn(async move {
            loop {
                let update = tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => break,
                    result = updates.recv() => match result {
                        Ok(update) => update,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                };
                let deliveries =
                    ctx.event_deliveries(SessionEventSubscription::WorkspaceSetupProgress);
                if deliveries.is_empty() && !ctx.owned_subscriptions() {
                    ctx.send_session(progress(&update, None)).await;
                }
                for (outbound, id) in deliveries {
                    outbound
                        .send_session(progress(&update, ctx.owned_frame_tag(&id)))
                        .await;
                }
            }
        });
    }

    pub(crate) async fn shutdown_setups(&self) {
        let runs = {
            let mut state = self.inner.setups.state();
            state.shutdown = true;
            state.runs.values().cloned().collect::<Vec<_>>()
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
        let snapshot = self
            .inner
            .setups
            .state()
            .snapshots
            .get(&request.workspace_id)
            .map(|v| v.snapshot.clone())
            .or(fallback);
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
        let supported = ctx.owned_subscriptions()
            && self
                .inner
                .setups
                .state()
                .observers
                .contains(&ctx.connection_id());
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
        let task = tokio::spawn(async move {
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
                    .send_session(progress(&update, Some(tag.clone())))
                    .await
                {
                    break;
                }
            }
        });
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
        if workspace.untrusted_source.is_some() {
            if !explicit {
                self.inner
                    .setups
                    .publish(&self.update_publisher(), id, &initial_snapshot(&workspace))
                    .await;
                return Ok(());
            }
            if self.inner.archives.archiving_at(id).is_some() || self.inner.setups.state().shutdown
            {
                return Err("Workspace is closing".into());
            }
            let root = checkout(&workspace).to_owned();
            let guard = self.inner.base_branch_locks.lock(root.clone()).await;
            let registry = self.inner.workspaces.clone();
            let key = id.to_owned();
            let cleared = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                approve_checkout(&registry, &key, Path::new(&root))
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            {
                let mut state = self.inner.setups.state();
                for key in &cleared {
                    state.snapshots.remove(key);
                }
            }
            workspace.untrusted_source = None;
            // Empty setup runs have no status transition to publish.
            let publisher = self.update_publisher();
            for key in cleared {
                publisher.publish_agent_status(&key).await;
            }
        }
        let (cancel, mut stop) = watch::channel(false);
        let mut state = self.inner.setups.state();
        if state.shutdown || self.inner.archives.archiving_at(id).is_some() {
            return Err("Workspace is closing".into());
        }
        if state.runs.contains_key(id) {
            return Err("Workspace setup already running".into());
        }
        state.runs.insert(id.to_owned(), cancel);
        let publisher = self.update_publisher();
        tokio::spawn(async move {
            let id = &workspace.workspace_id;
            let setups = &publisher.inner.setups;
            let mut snapshot = initial_snapshot(&workspace);
            setups.publish(&publisher, id, &snapshot).await;
            let result = execute(&publisher, &workspace, &mut snapshot, &mut stop).await;
            snapshot.status = if result.is_ok() {
                Status::Completed
            } else {
                Status::Failed
            };
            snapshot.error = result.err().into();
            setups.publish(&publisher, id, &snapshot).await;
            setups.state().runs.remove(id);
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

fn approve_checkout(
    registry: &WorkspaceRegistry,
    id: &str,
    root: &Path,
) -> io::Result<Vec<String>> {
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
    let mut cleared = vec![id.to_owned()];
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
                cleared.push(record.workspace_id);
            }
        }
    }
    Ok(cleared)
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

async fn execute(
    publisher: &WorkspaceUpdatePublisher,
    workspace: &WorkspaceRecord,
    snapshot: &mut WorkspaceSetupSnapshot,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let root = snapshot.detail.worktree_path.clone();
    let cwd = workspace.cwd.clone();
    let guard = publisher.inner.base_branch_locks.lock(root.clone()).await;
    let (commands, port) = tokio::task::spawn_blocking(move || {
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
    let setups = &publisher.inner.setups;
    let id = &workspace.workspace_id;
    for (index, command) in commands.into_iter().enumerate() {
        if *stop.borrow() {
            return Err("Setup cancelled".into());
        }
        let mut shell = Command::new("bash");
        shell
            .args(["-c", &command])
            .current_dir(&workspace.cwd)
            .env_remove("BASH_ENV")
            .env_remove("PASEO_PASSWORD")
            .env("PASEO_SOURCE_CHECKOUT_PATH", source)
            .env("PASEO_ROOT_PATH", source)
            .env("PASEO_WORKTREE_PATH", &snapshot.detail.worktree_path)
            .env("PASEO_BRANCH_NAME", &snapshot.detail.branch_name)
            .env("PASEO_WORKTREE_PORT", port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        snapshot.detail.commands.push(WorktreeSetupCommandSnapshot {
            index: index as u64 + 1,
            command,
            cwd: workspace.cwd.clone(),
            log: String::new(),
            status: SetupCommandStatus::Running,
            exit_code: None.into(),
            duration_ms: None,
        });
        setups.publish(publisher, id, snapshot).await;
        let start = Instant::now();
        let result = run_command(shell, publisher, id, snapshot, stop).await;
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
            setups.publish(publisher, id, snapshot).await;
            return Err(error.trim().to_owned());
        }
        entry.status = SetupCommandStatus::Completed;
        setups.publish(publisher, id, snapshot).await;
    }
    Ok(())
}

async fn run_command(
    mut shell: Command,
    publisher: &WorkspaceUpdatePublisher,
    id: &str,
    snapshot: &mut WorkspaceSetupSnapshot,
    stop: &mut watch::Receiver<bool>,
) -> Result<i32, String> {
    let mut child = shell.spawn().map_err(|e| e.to_string())?;
    let pid = child.id().expect("new child");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut out_open, mut err_open) = (true, true);
    loop {
        let bytes = tokio::select! {
            _ = stop.changed() => {
                // The shell and its descendants share a dedicated process group.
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
        publisher
            .inner
            .setups
            .publish(publisher, id, snapshot)
            .await;
    }
}
