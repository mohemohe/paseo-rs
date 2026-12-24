//! Workspace terminals: the daemon-wide manager (upstream `terminal-manager.ts`) and the
//! per-connection wire handlers (upstream `terminal-session-controller.ts`).
//!
//! On Unix each terminal runs in a process of its own (see [`host`]) and survives a restart of
//! the daemon. Without the command that runs those, and on Windows, terminals run in the daemon
//! process and end with it.

pub(crate) mod activity;
#[cfg(unix)]
mod host;
#[cfg(unix)]
mod processes;
mod screen;
mod session;
pub(crate) mod shell;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use paseo_protocol::binary_frames::{
    TerminalReplayMetadata, TerminalStreamFrame, TerminalStreamOpcode,
    decode_terminal_resize_payload, encode_terminal_replay_metadata, encode_terminal_stream_frame,
};
use paseo_protocol::{
    CaptureTerminalRequestPayload, CaptureTerminalResponsePayload, CreateTerminalRequestPayload,
    CreateTerminalResponsePayload, JsonNull, KillTerminalRequestPayload,
    KillTerminalResponsePayload, ListTerminalsRequestPayload, ListTerminalsResponsePayload,
    OptionalNullable, RenameTerminalRequestPayload, RenameTerminalResponsePayload,
    RequiredNullable, SessionOutboundMessage, SubscribeTerminalFailurePayload,
    SubscribeTerminalRequestPayload, SubscribeTerminalResponsePayload,
    SubscribeTerminalSuccessPayload, SubscribeTerminalsRequestPayload, TerminalActivityState,
    TerminalAttentionReason, TerminalClientMessage, TerminalDefaultColors, TerminalInfo,
    TerminalInputPayload, TerminalListItem, TerminalRestoreMode, TerminalSize,
    TerminalStreamExitPayload, TerminalsChangedPayload, UnsubscribeTerminalRequestPayload,
    UnsubscribeTerminalsRequestPayload,
};
use tokio::sync::{broadcast, watch};

use self::activity::ActivityChange;
#[cfg(unix)]
pub use self::host::{UnconfirmedTerminal, close_leftover_terminals, run_terminal_host};
use self::screen::Replay;
pub(crate) use self::session::TerminalSession;
use self::session::{PtyEvent, SpawnOptions, StreamEvent};
use crate::router::{OutboundSender, SessionContext, iso8601_utc_now};
use crate::services::access::grant::Needs;
use crate::services::plugin::lifecycle;
use crate::services::workspace::WorkspaceService;

/// Upstream `MAX_TERMINAL_STREAM_SLOTS`.
const MAX_STREAM_SLOTS: usize = 256;
/// Upstream `MAX_TERMINAL_OUTPUT_FRAME_BYTES`.
const MAX_OUTPUT_FRAME_BYTES: usize = 256 * 1024;
/// Upstream `TERMINAL_REPLAY_CHUNK_BYTES`.
const REPLAY_CHUNK_BYTES: usize = 64 * 1024;
/// Upstream `DEFAULT_VISIBLE_RESTORE_SCROLLBACK_LINES` / `MAX_VISIBLE_RESTORE_SCROLLBACK_LINES`.
const DEFAULT_VISIBLE_SCROLLBACK_LINES: u64 = 200;
const MAX_VISIBLE_SCROLLBACK_LINES: u64 = 500;
/// How long a kill reply waits for this connection's streams of the terminal to report
/// their exit first, as upstream detaches them before it kills.
const STREAM_EXIT_WAIT: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

struct Inner {
    /// In creation order.
    sessions: Mutex<Vec<Arc<TerminalSession>>>,
    /// The cwd of a terminal that was created, exited, or retitled.
    changes: broadcast::Sender<String>,
    activity: broadcast::Sender<ActivityChange>,
    host: OnceLock<Arc<shell::Host>>,
    /// The daemon's home, by which its plugins are found.
    home: OnceLock<PathBuf>,
    /// The next shutdown leaves the terminals to the next daemon.
    keep: AtomicBool,
    /// What terminals below a directory start with, such as a worktree's `PASEO_*` variables.
    directory_env: Mutex<HashMap<PathBuf, BTreeMap<String, String>>>,
    /// The terminal lists that connections without owned subscriptions follow.
    legacy_directories: Mutex<Vec<Arc<LegacyDirectory>>>,
}

struct LegacyDirectory {
    source: SessionContext,
    cwd: Option<String>,
    workspace_id: Option<String>,
}

/// Forgets the list once its subscription ends.
struct LegacyDirectoryGuard(TerminalService, Arc<LegacyDirectory>);

impl Drop for LegacyDirectoryGuard {
    fn drop(&mut self) {
        self.0
            .legacy_directories()
            .retain(|directory| !Arc::ptr_eq(directory, &self.1));
    }
}

#[derive(Clone)]
pub(crate) struct TerminalService {
    inner: Arc<Inner>,
}

impl Default for TerminalService {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                sessions: Mutex::default(),
                changes: broadcast::channel(256).0,
                activity: broadcast::channel(256).0,
                host: OnceLock::new(),
                home: OnceLock::new(),
                keep: AtomicBool::new(false),
                directory_env: Mutex::default(),
                legacy_directories: Mutex::default(),
            }),
        }
    }
}

pub(crate) struct CreateTerminal {
    pub(crate) cwd: String,
    pub(crate) workspace_id: String,
    /// Who asks, for the plugins: `client`, `agent`, `script` or `worktree`.
    pub(crate) source: &'static str,
    /// The command line it is opened for, also for the plugins.
    pub(crate) input: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) size: Option<TerminalSize>,
    pub(crate) default_colors: Option<TerminalDefaultColors>,
    pub(crate) initial_palette_owner: Option<u64>,
    pub(crate) is_script: bool,
    pub(crate) extra_env: Vec<(String, String)>,
    pub(crate) remove_env: Vec<String>,
}

fn lock(sessions: &Mutex<Vec<Arc<TerminalSession>>>) -> MutexGuard<'_, Vec<Arc<TerminalSession>>> {
    sessions.lock().expect("terminal sessions poisoned")
}

/// Whether terminals run in processes that outlive the daemon.
pub(crate) fn survive_restart() -> bool {
    cfg!(unix) && shell::bundled_cli().is_some()
}

impl TerminalService {
    fn sessions(&self) -> MutexGuard<'_, Vec<Arc<TerminalSession>>> {
        lock(&self.inner.sessions)
    }

    fn legacy_directories(&self) -> MutexGuard<'_, Vec<Arc<LegacyDirectory>>> {
        self.inner
            .legacy_directories
            .lock()
            .expect("terminal directories poisoned")
    }

    fn follow_legacy_directory(&self, directory: LegacyDirectory) -> LegacyDirectoryGuard {
        let directory = Arc::new(directory);
        self.legacy_directories().push(Arc::clone(&directory));
        LegacyDirectoryGuard(self.clone(), directory)
    }

    /// Upstream `hasDirectorySubscription`, for connections without owned subscriptions.
    pub(crate) fn legacy_followers(
        &self,
        change: &ActivityChange,
        refs: &[(String, String)],
    ) -> HashMap<u64, SessionContext> {
        self.legacy_directories()
            .iter()
            .filter(|directory| {
                directory
                    .workspace_id
                    .as_ref()
                    .is_none_or(|id| *id == change.workspace_id)
                    && directory
                        .cwd
                        .as_deref()
                        .is_none_or(|root| belongs_to_root(root, &change.cwd, refs))
            })
            .map(|directory| (directory.source.connection_id(), directory.source.clone()))
            .collect()
    }

    pub(crate) fn notify(&self, cwd: &str) {
        let _ = self.inner.changes.send(cwd.to_owned());
    }

    pub(crate) fn subscribe_changes(&self) -> broadcast::Receiver<String> {
        self.inner.changes.subscribe()
    }

    pub(crate) fn configure(&self, home: PathBuf, host: shell::Host) {
        let _ = self.inner.home.set(home);
        let _ = self.inner.host.set(Arc::new(host));
    }

    pub(crate) fn subscribe_activity(&self) -> broadcast::Receiver<ActivityChange> {
        self.inner.activity.subscribe()
    }

    /// Records what an agent hook reported. False when the token is not the terminal's.
    pub(crate) fn report_activity(
        &self,
        id: &str,
        token: &str,
        state: TerminalActivityState,
    ) -> bool {
        let Some(session) = self
            .get(id)
            .filter(|session| session.accepts_activity_token(token))
        else {
            return false;
        };
        session.report_activity(state);
        true
    }

    /// The user has the terminal on screen.
    pub(crate) fn clear_attention(&self, id: &str) {
        if let Some(session) = self.get(id) {
            session.clear_attention();
        }
    }

    /// Upstream `clearWorkspaceTerminalAttention`: a terminal that waits for input still does.
    pub(crate) fn clear_finished(&self, workspace_id: &str) {
        for session in self.all() {
            let finished = session.activity().is_some_and(|activity| {
                activity.attention_reason.as_value() == Some(&TerminalAttentionReason::Finished)
            });
            if finished && session.workspace_id == workspace_id {
                session.clear_attention();
            }
        }
    }

    pub(crate) async fn create(
        &self,
        mut request: CreateTerminal,
    ) -> Result<Arc<TerminalSession>, String> {
        if !is_absolute(&request.cwd) {
            return Err("cwd must be absolute path".to_owned());
        }
        self.apply_plugins(&mut request).await?;
        request.extra_env = self.directory_env(&request.cwd, request.extra_env);
        let name = request.name.unwrap_or_else(|| {
            let siblings = self
                .sessions()
                .iter()
                .filter(|session| session.cwd == request.cwd)
                .count();
            format!("Terminal {}", siblings + 1)
        });
        let dimension = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
        let (rows, cols) = request.size.map_or((24, 80), |size| {
            (dimension(size.rows), dimension(size.cols))
        });
        let options = SpawnOptions {
            id: uuid::Uuid::new_v4().to_string(),
            cwd: request.cwd,
            workspace_id: request.workspace_id,
            name,
            created_at: iso8601_utc_now(),
            command: request.command,
            args: request.args,
            rows,
            cols,
            default_colors: request.default_colors,
            initial_palette_owner: request.initial_palette_owner,
            is_script: request.is_script,
            extra_env: request.extra_env,
            remove_env: request.remove_env,
            host: self.inner.host.get().cloned(),
            #[cfg(unix)]
            program: self
                .inner
                .home
                .get()
                .and_then(|home| Some(host::Program::new(shell::bundled_cli()?, home))),
            activity: self.inner.activity.clone(),
        };
        let (session, events) =
            tokio::task::spawn_blocking(move || TerminalSession::spawn(options))
                .await
                .map_err(|error| error.to_string())??;
        self.run(&session, events);
        Ok(session)
    }

    /// Takes back the terminals an earlier daemon of this home left running.
    #[cfg(unix)]
    pub(crate) async fn adopt(&self) {
        let Some(home) = self.inner.home.get().cloned() else {
            return;
        };
        let connections = tokio::task::spawn_blocking(move || host::surviving(&home))
            .await
            .unwrap_or_default();
        for connection in connections {
            match TerminalSession::connect(connection, None, self.inner.activity.clone()) {
                Ok((session, events)) => self.run(&session, events),
                Err(error) => tracing::warn!(%error, "Cannot take back a running terminal"),
            }
        }
    }

    /// Lists the terminal until its program ends.
    fn run(
        &self,
        session: &Arc<TerminalSession>,
        events: tokio::sync::mpsc::UnboundedReceiver<PtyEvent>,
    ) {
        self.sessions().push(Arc::clone(session));
        let inner = Arc::downgrade(&self.inner);
        let running = Arc::clone(session);
        tokio::spawn(async move {
            let titles = inner.clone();
            let cwd = running.cwd.clone();
            Arc::clone(&running)
                .run(events, move || {
                    if let Some(inner) = titles.upgrade() {
                        let _ = inner.changes.send(cwd.clone());
                    }
                })
                .await;
            // Listings drop the terminal before its streams report the exit.
            if let Some(inner) = inner.upgrade() {
                lock(&inner.sessions).retain(|session| session.id != running.id);
                let _ = inner.changes.send(running.cwd.clone());
            }
            if !running.is_released() {
                running.clear_activity();
            }
            running.finish();
        });
        self.notify(&session.cwd);
    }

    /// Lets plugins change the environment or put the program behind a wrap.
    async fn apply_plugins(&self, request: &mut CreateTerminal) -> Result<(), String> {
        let Some(home) = self.inner.home.get() else {
            return Ok(());
        };
        let launch = lifecycle::before_terminal_create(
            home,
            lifecycle::TerminalLaunch {
                workspace_id: &request.workspace_id,
                cwd: &request.cwd,
                source: request.source,
                name: request.name.as_deref(),
                command: request.command.as_deref(),
                args: &request.args,
                input: request.input.as_deref(),
                env: std::mem::take(&mut request.extra_env).into_iter().collect(),
            },
        )
        .await?;
        if launch.wraps() {
            let program = request
                .command
                .take()
                .unwrap_or_else(session::default_shell);
            let args: Vec<_> = request.args.iter().map(String::as_str).collect();
            let (program, args) = launch.command(&program, &args);
            request.command = Some(program);
            request.args = args;
        }
        request.extra_env = launch.env.into_iter().collect();
        Ok(())
    }

    /// Upstream `registerCwdEnv`.
    pub(crate) fn register_directory_env(&self, dir: &str, env: BTreeMap<String, String>) {
        self.inner
            .directory_env
            .lock()
            .expect("terminal environments poisoned")
            .insert(PathBuf::from(dir), env);
    }

    /// The environment of the closest registered directory, with `own` over it.
    fn directory_env(&self, cwd: &str, own: Vec<(String, String)>) -> Vec<(String, String)> {
        let registered = self
            .inner
            .directory_env
            .lock()
            .expect("terminal environments poisoned");
        let mut env = registered
            .iter()
            .filter(|(dir, _)| Path::new(cwd).starts_with(dir))
            .max_by_key(|(dir, _)| dir.components().count())
            .map(|(_, env)| env.clone())
            .unwrap_or_default();
        env.extend(own);
        env.into_iter().collect()
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<TerminalSession>> {
        self.sessions()
            .iter()
            .find(|session| session.id == id)
            .cloned()
    }

    /// Every terminal, grouped by cwd in the order the cwds first appear (upstream iterates
    /// its per-cwd buckets).
    pub(crate) fn all(&self) -> Vec<Arc<TerminalSession>> {
        let sessions = self.sessions().clone();
        let mut cwds: Vec<&str> = Vec::new();
        for session in &sessions {
            if !cwds.contains(&session.cwd.as_str()) {
                cwds.push(&session.cwd);
            }
        }
        cwds.iter()
            .flat_map(|cwd| sessions.iter().filter(move |session| session.cwd == *cwd))
            .cloned()
            .collect()
    }

    pub(crate) fn rename(&self, id: &str, title: &str) -> bool {
        let Some(session) = self.get(id) else {
            return false;
        };
        if session.set_title(title) {
            self.notify(&session.cwd);
        }
        true
    }

    /// Upstream `killTerminalAndWait`: an unknown terminal is already gone.
    pub(crate) async fn kill(&self, id: &str) {
        if let Some(session) = self.get(id) {
            session.kill_and_wait().await;
        }
    }

    /// Upstream `killTerminalsForWorkspace`, run when a workspace is archived.
    pub(crate) async fn kill_workspace(&self, workspace_id: &str) {
        let sessions: Vec<_> = self
            .all()
            .into_iter()
            .filter(|session| session.workspace_id == workspace_id)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.kill_and_wait()))
            .await;
    }

    /// Says whether the shutdown that follows leaves the terminals running.
    pub(crate) fn keep_on_shutdown(&self, keep: bool) {
        self.inner.keep.store(keep, Ordering::SeqCst);
    }

    /// Daemon shutdown ends every terminal, or leaves it to the next daemon when asked to.
    pub(crate) async fn shut_down(&self) {
        let keep = self.inner.keep.load(Ordering::SeqCst);
        let sessions = self.all();
        #[cfg(unix)]
        let programs = {
            let running = sessions.iter().filter(|session| !session.has_exited());
            let pids: Vec<u32> = running.filter_map(|session| session.pid()).collect();
            let wanted = !keep && !pids.is_empty();
            let found =
                tokio::task::spawn_blocking(move || wanted.then(|| processes::Programs::of(&pids)));
            found.await.ok().flatten()
        };
        futures_util::future::join_all(sessions.iter().map(|session| async move {
            if keep {
                session.release().await;
            } else {
                session.kill_and_wait().await;
                #[cfg(unix)]
                if !session.has_exited()
                    && let Some(home) = self.inner.home.get()
                {
                    host::mark_closing(home, &session.id);
                }
            }
        }))
        .await;
        #[cfg(unix)]
        if let Some(programs) = programs {
            let left = tokio::task::spawn_blocking(move || programs.finish()).await;
            for program in left.unwrap_or_default() {
                tracing::warn!(pid = program.pid, detail = %program.detail, "Cannot end a program of a terminal");
            }
        }
    }

    /// The terminals a stop or a restart asked to end that may still run.
    #[cfg(unix)]
    pub(crate) async fn unconfirmed(&self) -> Vec<UnconfirmedTerminal> {
        let Some(home) = self.inner.home.get().cloned() else {
            return Vec::new();
        };
        tokio::task::spawn_blocking(move || host::unconfirmed(&home))
            .await
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Paths and workspace ownership
// ---------------------------------------------------------------------------

/// Upstream `assertAbsolutePath` accepts POSIX and Windows absolute paths.
fn is_absolute(path: &str) -> bool {
    Path::new(path).is_absolute()
        || path.starts_with('/')
        || path.starts_with('\\')
        || matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Upstream `isPathWithinRoot` / `isSameOrDescendantPath`.
fn is_within(root: &str, candidate: &str) -> bool {
    Path::new(candidate).starts_with(Path::new(root))
}

fn is_same_path(first: &str, second: &str) -> bool {
    is_within(first, second) && is_within(second, first)
}

/// The deepest active workspace root containing `cwd`.
fn owner_root<'a>(cwd: &str, roots: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    roots
        .into_iter()
        .filter(|root| is_within(root, cwd))
        .max_by_key(|root| root.len())
}

/// Upstream `terminalBelongsToRoot`: a terminal under a nested workspace root belongs to
/// that workspace, not to the outer one.
fn belongs_to_root(root: &str, terminal_cwd: &str, roots: &[(String, String)]) -> bool {
    match owner_root(terminal_cwd, roots.iter().map(|(_, cwd)| cwd.as_str())) {
        Some(owner) => is_same_path(root, owner),
        None => is_within(root, terminal_cwd),
    }
}

/// Upstream `resolveLegacyTerminalWorkspaceId`.
pub(crate) fn resolve_legacy_workspace(cwd: &str, refs: &[(String, String)]) -> Option<String> {
    if let Some((id, _)) = refs.iter().find(|(_, root)| is_same_path(root, cwd)) {
        return Some(id.clone());
    }
    let owner = owner_root(cwd, refs.iter().map(|(_, root)| root.as_str()))?;
    refs.iter()
        .find(|(_, root)| is_same_path(root, owner))
        .map(|(id, _)| id.clone())
}

/// Upstream `getTerminalsForWorkspaceRoot`.
pub(crate) fn terminals_for_root(
    terminals: &TerminalService,
    cwd: &str,
    workspace_id: Option<&str>,
    refs: &[(String, String)],
) -> Vec<Arc<TerminalSession>> {
    terminals
        .all()
        .into_iter()
        .filter(|session| is_within(cwd, &session.cwd))
        .filter(|session| workspace_id.is_none_or(|id| session.workspace_id == id))
        .filter(|session| refs.is_empty() || belongs_to_root(cwd, &session.cwd, refs))
        .collect()
}

fn activity_field(session: &TerminalSession) -> OptionalNullable<paseo_protocol::TerminalActivity> {
    session
        .activity()
        .map_or(OptionalNullable::Null, OptionalNullable::Value)
}

fn list_item(session: &TerminalSession, with_cwd: bool) -> TerminalListItem {
    TerminalListItem {
        created_at: OptionalNullable::Value(session.created_at.clone()),
        is_script: Some(session.is_script),
        id: session.id.clone(),
        name: session.name.clone(),
        cwd: with_cwd.then(|| session.cwd.clone()),
        workspace_id: Some(session.workspace_id.clone()),
        title: session.title(),
        activity: activity_field(session),
    }
}

/// Upstream `terminalSubscriptionKey`.
fn subscription_key(cwd: Option<&str>, workspace_id: Option<&str>) -> String {
    match (cwd, workspace_id) {
        (None, None) => "terminal-host".to_owned(),
        (None, Some(id)) => format!("{id}::terminal-host"),
        (Some(cwd), None) => cwd.to_owned(),
        (Some(cwd), Some(id)) => format!("{id}::{cwd}"),
    }
}

// ---------------------------------------------------------------------------
// Per-connection stream slots
// ---------------------------------------------------------------------------

struct StreamSlot {
    terminal_id: String,
    /// Host-assigned subscription id.
    subscription: String,
    connection_id: u64,
    session: Arc<TerminalSession>,
    subscriber: u64,
    cancel: watch::Sender<bool>,
}

/// The binary stream slots of one connection (upstream `activeStreams`).
#[derive(Default)]
pub(crate) struct TerminalStreams {
    next_slot: usize,
    slots: HashMap<u8, StreamSlot>,
}

impl TerminalStreams {
    fn insert(&mut self, entry: StreamSlot) -> Result<u8, StreamSlot> {
        for attempt in 0..MAX_STREAM_SLOTS {
            let candidate = (self.next_slot + attempt) % MAX_STREAM_SLOTS;
            let slot = u8::try_from(candidate).expect("slots fit in a byte");
            if self.slots.contains_key(&slot) {
                continue;
            }
            self.next_slot = (candidate + 1) % MAX_STREAM_SLOTS;
            self.slots.insert(slot, entry);
            return Ok(slot);
        }
        Err(entry)
    }

    fn remove(&mut self, subscription: &str) -> Option<StreamSlot> {
        let slot = self
            .slots
            .iter()
            .find(|(_, entry)| entry.subscription == subscription)
            .map(|(slot, _)| *slot)?;
        self.slots.remove(&slot)
    }

    fn streams_terminal(&self, terminal_id: &str) -> bool {
        self.slots
            .values()
            .any(|entry| entry.terminal_id == terminal_id)
    }
}

fn streams(ctx: &SessionContext) -> MutexGuard<'_, TerminalStreams> {
    ctx.terminal_streams()
        .lock()
        .expect("terminal streams poisoned")
}

fn release_stream(streams: &Mutex<TerminalStreams>, subscription: &str) {
    let (entry, still_attached) = {
        let mut guard = streams.lock().expect("terminal streams poisoned");
        let entry = guard.remove(subscription);
        let still_attached = entry.as_ref().is_some_and(|e| {
            guard.slots.values().any(|other| {
                other.terminal_id == e.terminal_id && other.connection_id == e.connection_id
            })
        });
        (entry, still_attached)
    };
    if let Some(entry) = entry {
        entry.cancel.send_replace(true);
        entry.session.detach(entry.subscriber);
        if !still_attached {
            entry.session.release_owner(entry.connection_id);
        }
    }
}

/// Upstream `handleBinaryFrame`: input and resize from the connection that owns the slot.
/// The caller checked `workspace.write`.
pub(crate) fn handle_stream_frame(ctx: &SessionContext, frame: TerminalStreamFrame<'_>) {
    let Some(session) = streams(ctx)
        .slots
        .get(&frame.slot)
        .map(|entry| Arc::clone(&entry.session))
    else {
        return;
    };
    match frame.opcode {
        TerminalStreamOpcode::Input => {
            let text = String::from_utf8_lossy(frame.payload);
            session.write_input(text.as_bytes());
        }
        TerminalStreamOpcode::Resize => {
            if let Some(resize) = decode_terminal_resize_payload(frame.payload) {
                session.apply_size(ctx.connection_id(), resize.rows, resize.cols, resize.intent);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

pub(crate) async fn list_terminals(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: ListTerminalsRequestPayload,
) {
    let terminals = workspace.terminals();
    let sessions = if let Some(id) = &request.workspace_id {
        terminals
            .all()
            .into_iter()
            .filter(|session| &session.workspace_id == id)
            .collect()
    } else if let Some(cwd) = &request.cwd {
        let refs = workspace.active_workspace_refs().await;
        terminals_for_root(terminals, cwd, None, &refs)
    } else {
        terminals.all()
    };
    ctx.send_session(SessionOutboundMessage::ListTerminalsResponse {
        payload: Box::new(ListTerminalsResponsePayload {
            cwd: request.cwd.filter(|cwd| !cwd.is_empty()),
            terminals: sessions
                .iter()
                .map(|session| list_item(session, true))
                .collect(),
            request_id: request.request_id,
        }),
    })
    .await;
}

async fn directory_snapshot(
    workspace: &WorkspaceService,
    cwd: Option<&str>,
    workspace_id: Option<&str>,
) -> Vec<TerminalListItem> {
    let terminals = workspace.terminals();
    match cwd {
        None => terminals
            .all()
            .iter()
            .filter(|session| workspace_id.is_none_or(|id| session.workspace_id == id))
            .map(|session| list_item(session, true))
            .collect(),
        Some(cwd) => {
            let refs = workspace.active_workspace_refs().await;
            terminals_for_root(terminals, cwd, workspace_id, &refs)
                .iter()
                .map(|session| list_item(session, false))
                .collect()
        }
    }
}

struct DirectoryDelivery {
    outbound: OutboundSender,
    tag: Option<String>,
    legacy: bool,
    cwd: Option<String>,
    workspace_id: Option<String>,
}

impl DirectoryDelivery {
    async fn send(&self, workspace: &WorkspaceService, request_id: Option<String>) -> bool {
        let terminals =
            directory_snapshot(workspace, self.cwd.as_deref(), self.workspace_id.as_deref()).await;
        self.outbound
            .send_session(SessionOutboundMessage::TerminalsChanged {
                payload: Box::new(TerminalsChangedPayload {
                    subscription_id: self.tag.clone(),
                    request_id,
                    // Legacy sources predate workspace-scoped directory snapshots.
                    workspace_id: (!self.legacy).then(|| self.workspace_id.clone()).flatten(),
                    cwd: self.cwd.clone(),
                    terminals,
                }),
            })
            .await
    }

    fn matches(&self, changed_cwd: &str) -> bool {
        self.cwd
            .as_deref()
            .is_none_or(|root| is_within(root, changed_cwd))
    }
}

pub(crate) async fn subscribe_terminals(
    ctx: &SessionContext,
    workspace: &Arc<WorkspaceService>,
    request: SubscribeTerminalsRequestPayload,
) {
    let request_id = request.request_id.clone().unwrap_or_default();
    let ids = match ctx.begin_subscription(&request_id, None) {
        Ok(ids) => ids,
        Err(message) => {
            if let Some(request_id) = request.request_id {
                ctx.send_handler_error(request_id, "subscribe_terminals_request", message)
                    .await;
            }
            return;
        }
    };
    let family = format!(
        "terminal-directory:{}",
        subscription_key(request.cwd.as_deref(), request.workspace_id.as_deref())
    );
    // Changes from here on reach the task; the initial snapshot is cut after this.
    let mut changes = workspace.terminals().subscribe_changes();
    let delivery = DirectoryDelivery {
        outbound: ctx.subscription_outbound(&ids.id),
        tag: ctx.owned_frame_tag(&ids.response_id),
        legacy: !ctx.owned_subscriptions(),
        cwd: request.cwd,
        workspace_id: request.workspace_id,
    };
    let followed = delivery.legacy.then(|| {
        workspace
            .terminals()
            .follow_legacy_directory(LegacyDirectory {
                source: ctx.clone(),
                cwd: delivery.cwd.clone(),
                workspace_id: delivery.workspace_id.clone(),
            })
    });
    let (cancel, mut cancelled) = watch::channel(false);
    for release in ctx.register_subscription(
        &family,
        ids,
        Box::new(move || {
            Box::pin(async move {
                cancel.send_replace(true);
            })
        }),
    ) {
        release().await;
    }
    if !delivery.send(workspace, request.request_id).await {
        return;
    }
    let workspace = Arc::clone(workspace);
    let mut disconnect = ctx.disconnect_watch();
    tokio::spawn(async move {
        let _followed = followed;
        loop {
            let changed = tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => return,
                _ = disconnect.wait_for(|closed| *closed) => return,
                changed = changes.recv() => changed,
            };
            // Coalesce a burst into one snapshot (upstream refresh/pending).
            let mut matched = match changed {
                Ok(cwd) => delivery.matches(&cwd),
                Err(broadcast::error::RecvError::Lagged(_)) => true,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            loop {
                match changes.try_recv() {
                    Ok(cwd) => matched |= delivery.matches(&cwd),
                    Err(broadcast::error::TryRecvError::Lagged(_)) => matched = true,
                    Err(_) => break,
                }
            }
            if matched && !delivery.send(&workspace, None).await {
                return;
            }
        }
    });
}

/// Upstream `releaseLegacySlot`; a modern source releases by subscription id instead.
pub(crate) async fn unsubscribe_terminals(
    ctx: &SessionContext,
    request: UnsubscribeTerminalsRequestPayload,
) {
    if ctx.owned_subscriptions() {
        return;
    }
    let family = format!(
        "terminal-directory:{}",
        subscription_key(request.cwd.as_deref(), request.workspace_id.as_deref())
    );
    if let Some(release) = ctx.take_family_release(&family) {
        release().await;
    }
}

async fn reply_create(
    ctx: &SessionContext,
    request_id: String,
    result: Result<TerminalInfo, String>,
) {
    let (terminal, error) = match result {
        Ok(info) => (RequiredNullable(Some(info)), RequiredNullable::null()),
        Err(error) => (RequiredNullable::null(), RequiredNullable(Some(error))),
    };
    ctx.send_session(SessionOutboundMessage::CreateTerminalResponse {
        payload: Box::new(CreateTerminalResponsePayload {
            terminal,
            error,
            request_id,
        }),
    })
    .await;
}

pub(crate) async fn create_terminal(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: CreateTerminalRequestPayload,
) {
    if let Some(agent_id) = request.agent_id.as_deref().filter(|id| !id.is_empty()) {
        let error = format!("Agent-backed terminals are no longer supported for agent {agent_id}");
        reply_create(ctx, request.request_id, Err(error)).await;
        return;
    }
    let refs = workspace.active_workspace_refs().await;
    let Some(workspace_id) = request
        .workspace_id
        .clone()
        .or_else(|| resolve_legacy_workspace(&request.cwd, &refs))
    else {
        reply_create(
            ctx,
            request.request_id,
            Err("workspaceId is required".to_owned()),
        )
        .await;
        return;
    };
    if !refs.iter().any(|(id, _)| *id == workspace_id) {
        let error = format!("Workspace {workspace_id} is not active or does not exist");
        tracing::error!(cwd = %request.cwd, %error, "Failed to create terminal");
        reply_create(ctx, request.request_id, Err(error)).await;
        return;
    }
    let created = workspace
        .terminals()
        .create(CreateTerminal {
            cwd: request.cwd.clone(),
            workspace_id,
            source: "client",
            input: None,
            name: request.name,
            command: request.command,
            args: request.args.unwrap_or_default(),
            size: request.size,
            initial_palette_owner: request.default_colors.as_ref().map(|_| ctx.connection_id()),
            default_colors: request.default_colors,
            is_script: false,
            extra_env: Vec::new(),
            remove_env: Vec::new(),
        })
        .await;
    let result = created.map(|session| TerminalInfo {
        created_at: OptionalNullable::Missing,
        is_script: Some(session.is_script),
        id: session.id.clone(),
        name: session.name.clone(),
        cwd: session.cwd.clone(),
        workspace_id: Some(session.workspace_id.clone()),
        title: session.title(),
        activity: activity_field(&session),
    });
    if let Err(error) = &result {
        tracing::error!(cwd = %request.cwd, %error, "Failed to create terminal");
    }
    reply_create(ctx, request.request_id, result).await;
}

pub(crate) async fn rename_terminal(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: RenameTerminalRequestPayload,
) {
    let title = request.title.trim();
    let outcome = if title.is_empty() {
        Err("Title is required")
    } else if title.encode_utf16().count() > 200 {
        Err("Title is too long")
    } else if workspace.terminals().rename(&request.terminal_id, title) {
        Ok(())
    } else {
        Err("Terminal not found")
    };
    ctx.send_session(SessionOutboundMessage::RenameTerminalResponse {
        payload: Box::new(RenameTerminalResponsePayload {
            request_id: request.request_id,
            success: outcome.is_ok(),
            error: RequiredNullable(outcome.err().map(str::to_owned)),
        }),
    })
    .await;
}

async fn reply_subscribe_failure(
    ctx: &SessionContext,
    request: SubscribeTerminalRequestPayload,
    error: &str,
) {
    ctx.send_session(SessionOutboundMessage::SubscribeTerminalResponse {
        payload: Box::new(SubscribeTerminalResponsePayload::Failure(
            SubscribeTerminalFailurePayload {
                terminal_id: request.terminal_id,
                error: error.to_owned(),
                request_id: request.request_id,
            },
        )),
    })
    .await;
}

/// Upstream `resolveTerminalRestoreSnapshotOptions`: `None` for a live attach, otherwise the
/// history line limit of the replay (`None` for all of it). No restore is a full snapshot.
fn replay_lines(
    restore: Option<&paseo_protocol::TerminalRestoreOptions>,
    chunked: bool,
) -> Option<Option<usize>> {
    let lines = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
    let Some(restore) = restore else {
        return Some(None);
    };
    match restore.mode {
        TerminalRestoreMode::Live => None,
        TerminalRestoreMode::FullSnapshot => {
            Some(restore.scrollback_lines.filter(|_| chunked).map(lines))
        }
        TerminalRestoreMode::VisibleSnapshot => {
            let requested = restore
                .scrollback_lines
                .unwrap_or(DEFAULT_VISIBLE_SCROLLBACK_LINES);
            let limit = if chunked {
                requested
            } else {
                requested.min(MAX_VISIBLE_SCROLLBACK_LINES)
            };
            Some(Some(lines(limit)))
        }
    }
}

pub(crate) async fn subscribe_terminal(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: SubscribeTerminalRequestPayload,
) {
    let Some(session) = workspace.terminals().get(&request.terminal_id) else {
        reply_subscribe_failure(ctx, request, "Terminal not found").await;
        return;
    };
    let ids = match ctx.begin_subscription(&request.request_id, None) {
        Ok(ids) => ids,
        Err(message) => {
            ctx.send_handler_error(request.request_id, "subscribe_terminal_request", message)
                .await;
            return;
        }
    };
    // COMPAT(ownedSubscriptions): legacy clients claim the size with their restore request.
    if !ctx.owned_subscriptions()
        && let Some(size) = request.restore.as_ref().and_then(|restore| restore.size)
    {
        session.apply_size(
            ctx.connection_id(),
            size.rows,
            size.cols,
            Some(paseo_protocol::TerminalSizeIntent::Claim),
        );
    }
    let host_id = ids.id.clone();
    let tag = ctx.owned_frame_tag(&ids.response_id);
    // The release holds the slot table, never the context whose registry stores it.
    let releasing = Arc::clone(ctx.terminal_streams());
    let released = host_id.clone();
    for release in ctx.register_subscription(
        &format!("terminal-output:{}", request.terminal_id),
        ids,
        Box::new(move || {
            Box::pin(async move {
                release_stream(&releasing, &released);
            })
        }),
    ) {
        release().await;
    }
    let id = &request.terminal_id;
    let place = serde_json::json!({"type": "subscribe_terminal_request", "terminalId": id});
    ctx.hold_subscription_to(&host_id, Needs::place(place));
    let chunked = ctx.delivery_capabilities().terminal_chunked_replay;
    let Some(attached) = session.attach(replay_lines(request.restore.as_ref(), chunked)) else {
        if let Some(release) = ctx.take_subscription_release(&host_id) {
            release().await;
        }
        reply_subscribe_failure(ctx, request, "Terminal not found").await;
        return;
    };
    let (cancel, cancelled) = watch::channel(false);
    let inserted = streams(ctx).insert(StreamSlot {
        terminal_id: request.terminal_id.clone(),
        subscription: host_id.clone(),
        connection_id: ctx.connection_id(),
        session: Arc::clone(&session),
        subscriber: attached.subscriber,
        cancel,
    });
    let slot = match inserted {
        Ok(slot) => slot,
        Err(_) => {
            session.detach(attached.subscriber);
            if let Some(release) = ctx.take_subscription_release(&host_id) {
                release().await;
            }
            tracing::warn!(terminal_id = %request.terminal_id, "Terminal stream slot exhaustion");
            reply_subscribe_failure(ctx, request, "No terminal stream slots available").await;
            return;
        }
    };
    ctx.send_session(SessionOutboundMessage::SubscribeTerminalResponse {
        payload: Box::new(SubscribeTerminalResponsePayload::Success(
            SubscribeTerminalSuccessPayload {
                terminal_id: request.terminal_id.clone(),
                slot,
                subscription_id: tag.clone(),
                error: JsonNull,
                request_id: request.request_id,
            },
        )),
    })
    .await;
    let overflow_scrollback_lines = usize::try_from(if chunked {
        DEFAULT_VISIBLE_SCROLLBACK_LINES
    } else {
        DEFAULT_VISIBLE_SCROLLBACK_LINES.min(MAX_VISIBLE_SCROLLBACK_LINES)
    })
    .unwrap_or(200);
    tokio::spawn(forward_stream(ForwardStream {
        ctx: ctx.clone(),
        host_id,
        tag,
        terminal_id: request.terminal_id,
        slot,
        chunked,
        session,
        overflow_scrollback_lines,
        attached,
        cancelled,
    }));
}

struct ForwardStream {
    ctx: SessionContext,
    host_id: String,
    tag: Option<String>,
    terminal_id: String,
    slot: u8,
    chunked: bool,
    session: Arc<TerminalSession>,
    overflow_scrollback_lines: usize,
    attached: session::Attached,
    cancelled: watch::Receiver<bool>,
}

/// Upstream `createTerminalRestoreDelivery`: chunked replay frames for capable clients, one
/// `Restore` frame otherwise.
async fn send_replay(outbound: &OutboundSender, slot: u8, chunked: bool, replay: Replay) -> bool {
    if !chunked {
        return outbound
            .send_binary_and_wait(encode_terminal_stream_frame(
                TerminalStreamOpcode::Restore,
                slot,
                &replay.data,
            ))
            .await;
    }
    let metadata = encode_terminal_replay_metadata(&TerminalReplayMetadata {
        rows: u32::from(replay.rows),
        cols: u32::from(replay.cols),
        retained_history_lines: u64::try_from(replay.retained_history_lines).unwrap_or(u64::MAX),
    });
    if !outbound
        .send_binary_and_wait(encode_terminal_stream_frame(
            TerminalStreamOpcode::ReplayBegin,
            slot,
            &metadata,
        ))
        .await
    {
        return false;
    }
    for chunk in replay.data.chunks(REPLAY_CHUNK_BYTES) {
        if !outbound
            .send_binary_and_wait(encode_terminal_stream_frame(
                TerminalStreamOpcode::ReplayData,
                slot,
                chunk,
            ))
            .await
        {
            return false;
        }
    }
    outbound
        .send_binary_and_wait(encode_terminal_stream_frame(
            TerminalStreamOpcode::ReplayEnd,
            slot,
            &[],
        ))
        .await
}

/// Sends the replay (or input-mode preamble for live attach), then live output coalesced
/// into frames of at most [`MAX_OUTPUT_FRAME_BYTES`], resyncing via a visible snapshot on
/// output overflow, and finally `terminal_stream_exit` when the terminal ends.
async fn forward_stream(stream: ForwardStream) {
    let ForwardStream {
        ctx,
        host_id,
        tag,
        terminal_id,
        slot,
        chunked,
        session,
        overflow_scrollback_lines,
        attached,
        mut cancelled,
    } = stream;
    let session::Attached {
        subscriber,
        replay,
        preamble,
        mut events,
        mut backlog,
    } = attached;
    let outbound = ctx.subscription_outbound(&host_id);
    let mut disconnect = ctx.disconnect_watch();
    if let Some(replay) = replay {
        if !send_replay(&outbound, slot, chunked, replay).await {
            return;
        }
    } else if let Some(preamble) = preamble
        && !preamble.is_empty()
        && !outbound
            .send_binary_and_wait(encode_terminal_stream_frame(
                TerminalStreamOpcode::Output,
                slot,
                &preamble,
            ))
            .await
    {
        return;
    }
    loop {
        let event = tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancelled| *cancelled) => return,
            _ = disconnect.wait_for(|closed| *closed) => return,
            event = events.recv() => event,
        };
        let mut output = match event {
            Some(StreamEvent::Output(bytes)) => bytes,
            Some(StreamEvent::Overflow) => {
                let Some((replay, next_events, next_backlog)) =
                    session.resync_visible_snapshot(subscriber, overflow_scrollback_lines)
                else {
                    break;
                };
                events = next_events;
                backlog = next_backlog;
                if !send_replay(&outbound, slot, chunked, replay).await {
                    return;
                }
                continue;
            }
            Some(StreamEvent::Exit) | None => break,
        };
        backlog.fetch_sub(output.len(), Ordering::SeqCst);
        let mut deferred = None;
        while output.len() < MAX_OUTPUT_FRAME_BYTES {
            match events.try_recv() {
                Ok(StreamEvent::Output(more)) => {
                    backlog.fetch_sub(more.len(), Ordering::SeqCst);
                    output.extend_from_slice(&more);
                }
                Ok(other) => {
                    deferred = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }
        for frame in output.chunks(MAX_OUTPUT_FRAME_BYTES) {
            if !outbound
                .send_binary_and_wait(encode_terminal_stream_frame(
                    TerminalStreamOpcode::Output,
                    slot,
                    frame,
                ))
                .await
            {
                return;
            }
        }
        match deferred {
            Some(StreamEvent::Overflow) => {
                let Some((replay, next_events, next_backlog)) =
                    session.resync_visible_snapshot(subscriber, overflow_scrollback_lines)
                else {
                    break;
                };
                events = next_events;
                backlog = next_backlog;
                if !send_replay(&outbound, slot, chunked, replay).await {
                    return;
                }
            }
            Some(StreamEvent::Exit) => break,
            _ => {}
        }
    }
    if *cancelled.borrow() {
        return;
    }
    outbound
        .send_session(SessionOutboundMessage::TerminalStreamExit {
            payload: Box::new(TerminalStreamExitPayload {
                subscription_id: tag,
                terminal_id,
                error: None,
            }),
        })
        .await;
    if let Some(release) = ctx.take_subscription_release(&host_id) {
        release().await;
    }
}

/// Upstream `releaseLegacySlot`; a modern source releases by subscription id instead.
pub(crate) async fn unsubscribe_terminal(
    ctx: &SessionContext,
    request: UnsubscribeTerminalRequestPayload,
) {
    if ctx.owned_subscriptions() {
        return;
    }
    if let Some(release) =
        ctx.take_family_release(&format!("terminal-output:{}", request.terminal_id))
    {
        release().await;
    }
}

pub(crate) fn terminal_input(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: TerminalInputPayload,
) {
    let Some(session) = workspace.terminals().get(&request.terminal_id) else {
        tracing::warn!(terminal_id = %request.terminal_id, "Terminal not found for input");
        return;
    };
    match request.message {
        TerminalClientMessage::Input { data } => session.write_input(data.as_bytes()),
        TerminalClientMessage::Resize { rows, cols, intent } => {
            session.apply_size(ctx.connection_id(), rows, cols, intent);
        }
        TerminalClientMessage::Palette {
            default_colors,
            intent,
        } => {
            session.apply_palette(ctx.connection_id(), &default_colors, intent);
        }
        TerminalClientMessage::Mouse { .. } => {}
    }
}

pub(crate) async fn kill_terminal(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: KillTerminalRequestPayload,
) {
    workspace.terminals().kill(&request.terminal_id).await;
    // Upstream detaches this connection's streams before it kills, so their exit comes first.
    let _ = tokio::time::timeout(STREAM_EXIT_WAIT, async {
        while streams(ctx).streams_terminal(&request.terminal_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    ctx.send_session(SessionOutboundMessage::KillTerminalResponse {
        payload: Box::new(KillTerminalResponsePayload {
            terminal_id: request.terminal_id,
            success: true,
            request_id: request.request_id,
        }),
    })
    .await;
}

/// Upstream `resolveCaptureLineIndex`.
fn capture_index(line: Option<i64>, total: usize, start: bool) -> i64 {
    let total = i64::try_from(total).unwrap_or(i64::MAX);
    if total == 0 {
        return if start { 0 } else { -1 };
    }
    let Some(line) = line else {
        return if start { 0 } else { total - 1 };
    };
    let resolved = if line < 0 { total + line } else { line };
    resolved.clamp(0, total - 1)
}

/// Upstream `captureTerminalLines`. The lines carry no ANSI either way.
pub(crate) fn capture_range(
    lines: Vec<String>,
    start: Option<i64>,
    end: Option<i64>,
) -> (Vec<String>, usize) {
    let total = lines.len();
    let first = capture_index(start, total, true);
    let last = capture_index(end, total, false);
    if total == 0 || first > last {
        return (Vec::new(), total);
    }
    let range = usize::try_from(first).unwrap_or(0)..=usize::try_from(last).unwrap_or(0);
    (lines[range].to_vec(), total)
}

pub(crate) async fn capture_terminal(
    ctx: &SessionContext,
    workspace: &WorkspaceService,
    request: CaptureTerminalRequestPayload,
) {
    let (lines, total) = match workspace.terminals().get(&request.terminal_id) {
        Some(session) => capture_range(session.capture(), request.start, request.end),
        None => (Vec::new(), 0),
    };
    ctx.send_session(SessionOutboundMessage::CaptureTerminalResponse {
        payload: Box::new(CaptureTerminalResponsePayload {
            terminal_id: request.terminal_id,
            lines,
            total_lines: u64::try_from(total).unwrap_or(u64::MAX),
            request_id: request.request_id,
        }),
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(count: usize) -> Vec<String> {
        (0..count).map(|line| line.to_string()).collect()
    }

    #[test]
    fn overflow_resyncs_with_visible_snapshot_and_continues_live() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let (session, events) = TerminalSession::spawn(SpawnOptions {
                id: "t-overflow".into(),
                cwd: dir.path().to_string_lossy().into_owned(),
                workspace_id: "ws-1".into(),
                name: "test".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                command: Some("/bin/sh".into()),
                args: vec!["-c".into(), "echo line1; echo line2; sleep 1".into()],
                rows: 5,
                cols: 20,
                default_colors: None,
                initial_palette_owner: None,
                is_script: false,
                extra_env: Vec::new(),
                remove_env: Vec::new(),
                host: None,
                #[cfg(unix)]
                program: None,
                activity: broadcast::channel(1).0,
            })
            .unwrap();
            session.set_max_backlog(4);
            let mut attached = session.attach(None).unwrap();
            let runner = Arc::clone(&session);
            let task = tokio::spawn(async move {
                runner.run(events, || {}).await;
            });
            let first = tokio::time::timeout(Duration::from_secs(3), attached.events.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(first, StreamEvent::Overflow), "{first:?}");
            let (replay, mut next_events, _next_backlog) = session
                .resync_visible_snapshot(attached.subscriber, 10)
                .expect("should resync after overflow");
            let text = String::from_utf8_lossy(&replay.data);
            assert!(text.contains("line1") || text.contains("line2"), "{text:?}");
            session.set_max_backlog(1024 * 1024);
            session.kill_and_wait().await;
            let _ = task.await;
            // Channel stays valid and receives subsequent events or closes cleanly.
            drop(next_events.try_recv());
        });
    }

    #[test]
    fn capture_ranges_follow_upstream() {
        assert_eq!(capture_range(lines(5), None, None).0, lines(5));
        assert_eq!(capture_range(lines(5), Some(-2), None).0, ["3", "4"]);
        assert_eq!(capture_range(lines(5), Some(1), Some(2)).0, ["1", "2"]);
        assert_eq!(
            capture_range(lines(5), Some(9), Some(-9)).0,
            Vec::<String>::new()
        );
        assert_eq!(capture_range(lines(0), None, None), (Vec::new(), 0));
    }

    #[test]
    fn workspace_ownership() {
        let refs = vec![
            ("outer".to_owned(), "/repo".to_owned()),
            ("inner".to_owned(), "/repo/nested".to_owned()),
        ];
        assert_eq!(
            resolve_legacy_workspace("/repo", &refs).as_deref(),
            Some("outer")
        );
        assert_eq!(
            resolve_legacy_workspace("/repo/src", &refs).as_deref(),
            Some("outer")
        );
        assert_eq!(
            resolve_legacy_workspace("/repo/nested/x", &refs).as_deref(),
            Some("inner")
        );
        assert_eq!(resolve_legacy_workspace("/elsewhere", &refs), None);
        assert!(belongs_to_root("/repo", "/repo/src", &refs));
        assert!(!belongs_to_root("/repo", "/repo/nested/x", &refs));
        assert!(!is_within("/repo/b", "/repo/bc"));
        assert_eq!(subscription_key(None, None), "terminal-host");
        assert_eq!(subscription_key(Some("/a"), Some("w")), "w::/a");
        assert_eq!(subscription_key(None, Some("w")), "w::terminal-host");
    }

    #[test]
    fn restore_modes() {
        use paseo_protocol::TerminalRestoreOptions;
        let restore = |mode, scrollback_lines| TerminalRestoreOptions {
            mode,
            scrollback_lines,
            size: None,
        };
        assert_eq!(replay_lines(None, false), Some(None));
        assert_eq!(
            replay_lines(Some(&restore(TerminalRestoreMode::Live, None)), true),
            None
        );
        assert_eq!(
            replay_lines(
                Some(&restore(TerminalRestoreMode::FullSnapshot, Some(5))),
                false
            ),
            Some(None)
        );
        assert_eq!(
            replay_lines(
                Some(&restore(TerminalRestoreMode::FullSnapshot, Some(5))),
                true
            ),
            Some(Some(5))
        );
        assert_eq!(
            replay_lines(
                Some(&restore(TerminalRestoreMode::VisibleSnapshot, None)),
                true
            ),
            Some(Some(200))
        );
        assert_eq!(
            replay_lines(
                Some(&restore(TerminalRestoreMode::VisibleSnapshot, Some(900))),
                false
            ),
            Some(Some(500))
        );
    }
}
