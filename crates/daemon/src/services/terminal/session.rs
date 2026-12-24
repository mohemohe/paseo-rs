//! One PTY-backed terminal (upstream `terminal.ts` `createTerminal`): the process, the screen
//! model every byte of output passes through, and the live subscribers of that output.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    TerminalActivity, TerminalActivityState, TerminalDefaultColors, TerminalSizeIntent,
};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;

use super::activity::{ActivityChange, Tracker};
#[cfg(unix)]
use super::host;
use super::screen::{self, Callbacks, Palette, Replay, ScrollRegionTracker};

/// Upstream `TERMINAL_TITLE_DEBOUNCE_MS`.
const TITLE_DEBOUNCE: Duration = Duration::from_millis(150);
/// Output still in flight when the process exits belongs to the terminal.
const EXIT_DRAIN: Duration = Duration::from_millis(200);
/// Upstream `MAX_CLIENT_BUFFERED_BYTES`: a viewer this far behind resyncs via snapshot.
const DEFAULT_MAX_SUBSCRIBER_BACKLOG: usize = 4 * 1024 * 1024;
const READ_BUFFER_BYTES: usize = 64 * 1024;
/// Upstream `killAndWait` defaults.
const KILL_GRACE: Duration = Duration::from_secs(2);
const FORCE_KILL_GRACE: Duration = Duration::from_secs(1);
/// How long a terminal in another process may take to end, both graces included.
pub(super) const KILL_WAIT: Duration = Duration::from_secs(5);

/// Upstream `RUNTIME_CONTROL_ENV_KEYS` (`paseo-env.ts`) plus the daemon password, which no
/// process the daemon starts may inherit.
pub(super) const STRIPPED_ENV: &[&str] = &[
    "PASEO_NODE_ENV",
    "PASEO_DESKTOP_MANAGED",
    "PASEO_SUPERVISED",
    "ELECTRON_RUN_AS_NODE",
    "ELECTRON_NO_ATTACH_CONSOLE",
    "ESBUILD_BINARY_PATH",
    "PASEO_PASSWORD",
];

pub(crate) struct SpawnOptions {
    pub(crate) id: String,
    pub(crate) cwd: String,
    pub(crate) workspace_id: String,
    pub(crate) name: String,
    pub(crate) created_at: String,
    pub(crate) command: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) rows: u16,
    pub(crate) cols: u16,
    pub(crate) default_colors: Option<TerminalDefaultColors>,
    pub(crate) initial_palette_owner: Option<u64>,
    pub(crate) is_script: bool,
    pub(crate) extra_env: Vec<(String, String)>,
    pub(crate) remove_env: Vec<String>,
    pub(crate) host: Option<Arc<super::shell::Host>>,
    /// Runs the terminal in a process that outlives the daemon.
    #[cfg(unix)]
    pub(crate) program: Option<host::Program>,
    pub(crate) activity: broadcast::Sender<ActivityChange>,
}

/// What stays the same for as long as the terminal runs, whichever daemon holds it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Identity {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) cwd: String,
    pub(super) workspace_id: String,
    pub(super) created_at: String,
    pub(super) is_script: bool,
    pub(super) activity_token: String,
}

/// A terminal about to start on a PTY of this process.
pub(super) struct Start {
    identity: Identity,
    command: CommandBuilder,
    rows: u16,
    cols: u16,
    palette: Palette,
    palette_owner: Option<u64>,
    title: Option<String>,
}

#[cfg(unix)]
impl Start {
    pub(super) fn of(launch: host::Launch) -> Self {
        let argv = launch.argv.into_iter().map(Into::into).collect();
        let mut command = CommandBuilder::from_argv(argv);
        command.env_clear();
        for (key, value) in launch.env {
            command.env(key, value);
        }
        command.cwd(&launch.identity.cwd);
        Self {
            identity: launch.identity,
            command,
            rows: launch.rows,
            cols: launch.cols,
            palette: Palette::resolve(launch.default_colors.as_ref()),
            palette_owner: None,
            title: launch.title,
        }
    }
}

/// Where the program of a terminal runs.
enum Backend {
    Pty {
        input: std::sync::mpsc::Sender<Vec<u8>>,
        master: Mutex<Box<dyn MasterPty + Send>>,
        killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    },
    /// In a host process, which also answers what the program asks its terminal.
    #[cfg(unix)]
    Host(host::Controller),
}

/// What a stream subscriber receives after its replay cut.
#[derive(Debug)]
pub(crate) enum StreamEvent {
    Output(Vec<u8>),
    Exit,
    /// The subscriber fell more than `max_backlog` bytes behind and should resync from a snapshot.
    Overflow,
}

pub(crate) struct Attached {
    pub(crate) subscriber: u64,
    pub(crate) replay: Option<Replay>,
    /// Input modes to replay on a live-only attach (upstream `replayPreamble`).
    pub(crate) preamble: Option<Vec<u8>>,
    pub(crate) events: mpsc::UnboundedReceiver<StreamEvent>,
    /// Bytes sent to `events` and not yet received.
    pub(crate) backlog: Arc<AtomicUsize>,
}

pub(super) enum PtyEvent {
    Output(Vec<u8>),
    ReaderClosed,
    Exited(Option<i32>),
}

struct Subscriber {
    id: u64,
    events: mpsc::UnboundedSender<StreamEvent>,
    backlog: Arc<AtomicUsize>,
    overflowed: bool,
}

struct State {
    parser: vt100::Parser<Callbacks>,
    scroll_regions: ScrollRegionTracker,
    /// The start of a UTF-8 sequence the next read completes.
    carry: Vec<u8>,
    title: Option<String>,
    /// A title set by rename; OSC titles no longer apply (upstream `titleMode`).
    manual_title: bool,
    exited: bool,
    exit_code: Option<i32>,
    subscribers: Vec<Subscriber>,
    next_subscriber: u64,
    /// The connection whose `claim` resize owns the size (upstream size ownership).
    size_owner: Option<u64>,
    /// The connection whose `claim` palette owns the OSC query colors.
    palette_owner: Option<u64>,
    activity: Tracker,
}

pub(crate) struct TerminalSession {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) cwd: String,
    pub(crate) workspace_id: String,
    pub(crate) created_at: String,
    pub(crate) is_script: bool,
    /// Authenticates the activity reports of the agent hooks running in this terminal.
    activity_token: String,
    activity_changes: broadcast::Sender<ActivityChange>,
    max_backlog: AtomicUsize,
    state: Mutex<State>,
    backend: Backend,
    pid: Option<u32>,
    exited: watch::Sender<bool>,
}

/// Upstream `resolveDefaultTerminalShell`.
pub(super) fn default_shell() -> String {
    if cfg!(windows) {
        std::env::var("ComSpec")
            .or_else(|_| std::env::var("COMSPEC"))
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "C:\\Windows\\System32\\cmd.exe".to_owned())
    } else {
        std::env::var("SHELL")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned())
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Upstream `assertTerminalCommandCanStart`: a command that cannot start fails the create
/// instead of opening a terminal that only reports the failure.
fn check_command(command: &str, cwd: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let found = if command.contains('/') {
            is_executable_file(&cwd.join(command))
        } else {
            std::env::var_os("PATH").is_some_and(|path| {
                std::env::split_paths(&path).any(|dir| {
                    let dir = if dir.is_absolute() {
                        dir
                    } else {
                        cwd.join(dir)
                    };
                    is_executable_file(&dir.join(command))
                })
            })
        };
        if !found {
            return Err(format!("{command}: command not found"));
        }
    }
    #[cfg(not(unix))]
    let _ = (command, cwd);
    Ok(())
}

/// Upstream `normalizeProcessTitle` / `humanizeProcessTitle`: collapse whitespace, shorten
/// path-like tokens to basenames, strip login-shell leading `-`, and unwrap leading `env`.
fn process_title(command: &str, args: &[String]) -> Option<String> {
    let joined = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    humanize_process_title(&joined)
}

pub(super) fn humanize_process_title(raw: &str) -> Option<String> {
    let mut tokens: Vec<String> = raw
        .split_whitespace()
        .map(|token| {
            let (quote, raw) = match token.as_bytes() {
                [b'"', .., b'"'] | [b'\'', .., b'\''] if token.len() >= 2 => {
                    (&token[..1], &token[1..token.len() - 1])
                }
                _ => ("", token),
            };
            let (prefix, value) = match raw.split_once('=') {
                Some((name, value))
                    if !value.is_empty()
                        && name
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
                {
                    (&raw[..=name.len()], value)
                }
                _ => ("", raw),
            };
            if raw.is_empty() || !value.contains('/') {
                return token.to_owned();
            }
            let base = Path::new(value).file_name().map_or_else(
                || value.to_owned(),
                |name| name.to_string_lossy().into_owned(),
            );
            format!("{quote}{prefix}{base}{quote}")
        })
        .collect();
    if tokens.is_empty() {
        return None;
    }
    if tokens[0] == "env" && tokens.len() > 1 {
        let mut idx = 1;
        while idx < tokens.len() {
            let token = &tokens[idx];
            if let Some((name, _)) = token.split_once('=')
                && !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                idx += 1;
            } else {
                break;
            }
        }
        if idx < tokens.len() {
            tokens.drain(..idx);
        }
    }
    if let Some(first) = tokens.first_mut()
        && let Some(stripped) = first.strip_prefix('-')
        && !stripped.is_empty()
        && !stripped.starts_with('-')
    {
        *first = stripped.to_owned();
    }
    let normalized = tokens.join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

impl TerminalSession {
    /// Starts the terminal, in a host process when there is one to run it. The returned
    /// receiver feeds [`Self::run`].
    pub(super) fn spawn(
        options: SpawnOptions,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<PtyEvent>), String> {
        let cwd = Path::new(&options.cwd);
        if !cwd.exists() {
            return Err(format!("Directory does not exist: {}", options.cwd));
        }
        if !cwd.is_dir() {
            return Err(format!("Path is not a directory: {}", options.cwd));
        }
        if let Some(command) = &options.command {
            check_command(command, cwd)?;
        }
        let palette = Palette::resolve(options.default_colors.as_ref());
        let program = options.command.clone().unwrap_or_else(default_shell);
        let mut builder = CommandBuilder::new(&program);
        builder.args(&options.args);
        builder.cwd(&options.cwd);
        for key in STRIPPED_ENV {
            builder.env_remove(key);
        }
        for key in &options.remove_env {
            builder.env_remove(key);
        }
        builder.env("TERM", "xterm-256color");
        builder.env("TERM_PROGRAM", "kitty");
        builder.env("COLORFGBG", palette.color_fg_bg());
        builder.env("PASEO_WORKSPACE_ID", &options.workspace_id);
        builder.env("PASEO_TERMINAL_ID", &options.id);
        for (key, value) in &options.extra_env {
            builder.env(key, value);
        }
        let activity_token = uuid::Uuid::new_v4().to_string();
        if let Some(host) = &options.host {
            host.apply(&mut builder, &program, &activity_token);
        }
        let title = options
            .command
            .as_deref()
            .and_then(|command| process_title(command, &options.args));
        let identity = Identity {
            id: options.id,
            name: options.name,
            cwd: options.cwd,
            workspace_id: options.workspace_id,
            created_at: options.created_at,
            is_script: options.is_script,
            activity_token,
        };
        #[cfg(unix)]
        if let Some(host) = &options.program {
            let launch = host::Launch {
                identity: identity.clone(),
                argv: std::iter::once(program).chain(options.args).collect(),
                env: builder
                    .iter_full_env_as_str()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
                rows: options.rows,
                cols: options.cols,
                default_colors: options.default_colors.clone(),
                title: title.clone(),
            };
            let started = host::launch(host, &launch).and_then(|connection| {
                Self::connect(
                    connection,
                    options.initial_palette_owner,
                    options.activity.clone(),
                )
                .map_err(|error| error.to_string())
            });
            match started {
                Ok(started) => return Ok(started),
                // Starting it here reports what is wrong with the terminal itself.
                Err(error) => tracing::warn!(
                    %error,
                    "Cannot start a terminal host; the terminal ends with the daemon"
                ),
            }
        }
        Self::start(
            Start {
                identity,
                command: builder,
                rows: options.rows,
                cols: options.cols,
                palette,
                palette_owner: options.initial_palette_owner,
                title,
            },
            options.activity,
        )
    }

    /// Takes over a terminal that runs in a host process.
    #[cfg(unix)]
    pub(super) fn connect(
        connection: host::Connection,
        palette_owner: Option<u64>,
        activity: broadcast::Sender<ActivityChange>,
    ) -> std::io::Result<(Arc<Self>, mpsc::UnboundedReceiver<PtyEvent>)> {
        let (stream, state, replay) = connection.into_parts();
        let (controller, events) = host::Connection::run(stream)?;
        let session = Self::new(
            state.identity,
            Backend::Host(controller),
            state.pid,
            (state.rows, state.cols),
            Palette::resolve(None),
            palette_owner,
            activity,
        );
        {
            let mut model = session.state();
            model.parser.process(&replay);
            model.scroll_regions.feed(&replay);
            model.title = state.title;
            model.manual_title = state.manual_title;
            model.activity = Tracker::restored(state.activity);
        }
        Ok((session, events))
    }

    /// Starts the program on a new PTY of this process.
    pub(super) fn start(
        start: Start,
        activity: broadcast::Sender<ActivityChange>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<PtyEvent>), String> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: start.rows,
                cols: start.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| error.to_string())?;
        let mut child = pair
            .slave
            .spawn_command(start.command)
            .map_err(|error| error.to_string())?;
        // The master must see EOF once the program and its descendants close the terminal.
        drop(pair.slave);
        let killer = child.clone_killer();
        let pid = child.process_id();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| error.to_string())?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|error| error.to_string())?;

        let (events, receiver) = mpsc::unbounded_channel();
        let output = events.clone();
        std::thread::Builder::new()
            .name("paseo-terminal-read".into())
            .spawn(move || {
                let mut buffer = vec![0; READ_BUFFER_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            if output
                                .send(PtyEvent::Output(buffer[..read].to_vec()))
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = output.send(PtyEvent::ReaderClosed);
            })
            .map_err(|error| error.to_string())?;
        std::thread::Builder::new()
            .name("paseo-terminal-wait".into())
            .spawn(move || {
                let code = child
                    .wait()
                    .ok()
                    .and_then(|status| i32::try_from(status.exit_code()).ok());
                let _ = events.send(PtyEvent::Exited(code));
            })
            .map_err(|error| error.to_string())?;
        let (input, inputs) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("paseo-terminal-write".into())
            .spawn(move || {
                for data in inputs {
                    if writer
                        .write_all(&data)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;

        let session = Self::new(
            start.identity,
            Backend::Pty {
                input,
                master: Mutex::new(pair.master),
                killer: Mutex::new(killer),
            },
            pid,
            (start.rows, start.cols),
            start.palette,
            start.palette_owner,
            activity,
        );
        session.state().title = start.title;
        Ok((session, receiver))
    }

    fn new(
        identity: Identity,
        backend: Backend,
        pid: Option<u32>,
        (rows, cols): (u16, u16),
        palette: Palette,
        palette_owner: Option<u64>,
        activity: broadcast::Sender<ActivityChange>,
    ) -> Arc<Self> {
        let rows = NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN);
        let cols = NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN);
        Arc::new(Self {
            id: identity.id,
            name: identity.name,
            cwd: identity.cwd,
            workspace_id: identity.workspace_id,
            created_at: identity.created_at,
            is_script: identity.is_script,
            activity_token: identity.activity_token,
            activity_changes: activity,
            max_backlog: AtomicUsize::new(DEFAULT_MAX_SUBSCRIBER_BACKLOG),
            state: Mutex::new(State {
                parser: vt100::Parser::new_with_callbacks(
                    rows,
                    cols,
                    screen::SCROLLBACK_LINES,
                    Callbacks::new(palette),
                ),
                scroll_regions: ScrollRegionTracker::new(rows.get()),
                carry: Vec::new(),
                title: None,
                manual_title: false,
                exited: false,
                exit_code: None,
                subscribers: Vec::new(),
                next_subscriber: 0,
                size_owner: None,
                palette_owner,
                activity: Tracker::default(),
            }),
            backend,
            pid,
            exited: watch::channel(false).0,
        })
    }

    /// What the next daemon learns about this terminal.
    #[cfg(unix)]
    pub(super) fn host_state(&self) -> host::HostState {
        let state = self.state();
        let (rows, cols) = state.parser.screen().size();
        host::HostState {
            identity: Identity {
                id: self.id.clone(),
                name: self.name.clone(),
                cwd: self.cwd.clone(),
                workspace_id: self.workspace_id.clone(),
                created_at: self.created_at.clone(),
                is_script: self.is_script,
                activity_token: self.activity_token.clone(),
            },
            pid: self.pid,
            rows: rows.get(),
            cols: cols.get(),
            title: state.title.clone(),
            manual_title: state.manual_title,
            activity: state.activity.current().cloned(),
        }
    }

    /// Keeps what the daemon knows for the next one.
    #[cfg(unix)]
    pub(super) fn restore_activity(&self, activity: Option<TerminalActivity>) {
        self.state().activity = Tracker::restored(activity);
    }

    /// Ends the hold of this daemon on the terminal. Its program runs on when it lives in a
    /// host process and ends otherwise.
    pub(super) async fn release(&self) {
        #[cfg(unix)]
        if let Backend::Host(controller) = &self.backend {
            controller.detach();
            self.wait_exit(FORCE_KILL_GRACE).await;
            return;
        }
        self.kill_and_wait().await;
    }

    /// The terminal was left to the next daemon: that it ended here says nothing about it.
    pub(crate) fn is_released(&self) -> bool {
        match &self.backend {
            Backend::Pty { .. } => false,
            #[cfg(unix)]
            Backend::Host(controller) => controller.is_detached(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("terminal state poisoned")
    }

    /// Feeds PTY output through the screen model and to every subscriber, until the process
    /// exits and its output is drained. `changed` runs when the OSC title changes. The caller
    /// then calls [`Self::finish`].
    pub(super) async fn run(
        self: Arc<Self>,
        mut events: mpsc::UnboundedReceiver<PtyEvent>,
        changed: impl Fn(),
    ) {
        let mut pending_title: Option<(Instant, Option<String>)> = None;
        let mut reader_closed = false;
        let mut exit_deadline: Option<Instant> = None;
        loop {
            let title_due = pending_title.as_ref().map(|(due, _)| *due);
            tokio::select! {
                event = events.recv() => match event {
                    Some(PtyEvent::Output(bytes)) => {
                        if let Some(title) = self.ingest(bytes) {
                            pending_title = Some((Instant::now() + TITLE_DEBOUNCE, title));
                        }
                    }
                    Some(PtyEvent::ReaderClosed) => {
                        reader_closed = true;
                        if exit_deadline.is_some() {
                            break;
                        }
                    }
                    Some(PtyEvent::Exited(code)) => {
                        self.state().exit_code = code;
                        if reader_closed {
                            break;
                        }
                        exit_deadline = Some(Instant::now() + EXIT_DRAIN);
                    }
                    None => break,
                },
                () = tokio::time::sleep_until(title_due.unwrap_or_else(Instant::now)),
                    if title_due.is_some() =>
                {
                    if let Some((_, title)) = pending_title.take()
                        && self.set_auto_title(title)
                    {
                        changed();
                    }
                }
                () = tokio::time::sleep_until(exit_deadline.unwrap_or_else(Instant::now)),
                    if exit_deadline.is_some() => break,
            }
        }
    }

    /// Returns the debounced title candidate when the output set one.
    fn ingest(&self, bytes: Vec<u8>) -> Option<Option<String>> {
        let (replies, title) = {
            let mut state = self.state();
            if state.exited {
                return None;
            }
            let mut data = std::mem::take(&mut state.carry);
            data.extend_from_slice(&bytes);
            let complete = screen::complete_utf8_len(&data);
            state.carry = data.split_off(complete);
            if data.is_empty() {
                return None;
            }
            state.parser.process(&data);
            state.scroll_regions.feed(&data);
            let callbacks = state.parser.callbacks_mut();
            let replies = callbacks.take_replies();
            let title = callbacks.take_title();
            let title = (!state.manual_title)
                .then_some(title)
                .flatten()
                .map(|title| (!title.trim().is_empty()).then_some(title));
            let max_backlog = self.max_backlog.load(Ordering::Relaxed);
            state.subscribers.retain_mut(|subscriber| {
                if subscriber.overflowed {
                    return !subscriber.events.is_closed();
                }
                let backlog = subscriber.backlog.fetch_add(data.len(), Ordering::SeqCst);
                if backlog + data.len() > max_backlog {
                    subscriber.overflowed = true;
                    return subscriber.events.send(StreamEvent::Overflow).is_ok();
                }
                subscriber
                    .events
                    .send(StreamEvent::Output(data.clone()))
                    .is_ok()
            });
            (replies, title)
        };
        if let Backend::Pty { input, .. } = &self.backend
            && !replies.is_empty()
        {
            let _ = input.send(replies);
        }
        title
    }

    fn set_auto_title(&self, title: Option<String>) -> bool {
        let mut state = self.state();
        if state.manual_title || state.exited || state.title == title {
            return false;
        }
        state.title = title;
        true
    }

    /// Ends every stream with `Exit`; runs after the manager dropped the terminal.
    pub(super) fn finish(&self) {
        {
            let mut state = self.state();
            state.exited = true;
            for subscriber in state.subscribers.drain(..) {
                let _ = subscriber.events.send(StreamEvent::Exit);
            }
        }
        self.exited.send_replace(true);
    }

    pub(crate) fn activity(&self) -> Option<TerminalActivity> {
        self.state().activity.current().cloned()
    }

    pub(super) fn accepts_activity_token(&self, token: &str) -> bool {
        paseo_core::auth::tokens_equal(&self.activity_token, token)
    }

    pub(super) fn report_activity(&self, state: TerminalActivityState) {
        self.update_activity(|tracker| tracker.report(state));
    }

    pub(super) fn clear_attention(&self) {
        self.update_activity(Tracker::clear_attention);
    }

    /// The process ended, and with it whatever its agent was doing.
    pub(super) fn clear_activity(&self) {
        self.update_activity(Tracker::clear);
    }

    fn update_activity(
        &self,
        update: impl FnOnce(&mut Tracker) -> Option<Option<TerminalActivity>>,
    ) {
        // Sent under the lock, so changes arrive in the order they happened.
        let mut state = self.state();
        if let Some(previous) = update(&mut state.activity) {
            #[cfg(unix)]
            if let Backend::Host(controller) = &self.backend {
                controller.request(&host::Request::Activity {
                    activity: state.activity.current().cloned(),
                });
            }
            let _ = self.activity_changes.send(ActivityChange {
                terminal_id: self.id.clone(),
                name: self.name.clone(),
                cwd: self.cwd.clone(),
                workspace_id: self.workspace_id.clone(),
                activity: state.activity.current().cloned(),
                previous,
            });
        }
    }

    pub(crate) fn title(&self) -> Option<String> {
        self.state().title.clone()
    }

    /// Upstream `setTitle`: a manual title replaces OSC titles for good. Returns whether the
    /// title changed.
    pub(crate) fn set_title(&self, title: &str) -> bool {
        let title = title.trim();
        if title.is_empty() {
            return false;
        }
        let mut state = self.state();
        state.manual_title = true;
        if state.title.as_deref() == Some(title) {
            return false;
        }
        state.title = Some(title.to_owned());
        #[cfg(unix)]
        if let Backend::Host(controller) = &self.backend {
            controller.request(&host::Request::Title {
                title: title.to_owned(),
            });
        }
        true
    }

    /// Registers a stream subscriber. The replay (when asked for, with at most that many
    /// history lines) or input-mode preamble (for live-only attach) and the live output after
    /// it are cut under one lock, so no output is lost or repeated between them. `None` once
    /// the terminal has exited.
    pub(crate) fn attach(&self, replay: Option<Option<usize>>) -> Option<Attached> {
        let mut state = self.state();
        if state.exited {
            return None;
        }
        let (replay, preamble) = match replay {
            Some(lines) => {
                let regions = state.scroll_regions;
                (
                    Some(screen::serialize_replay(&mut state.parser, &regions, lines)),
                    None,
                )
            }
            None => {
                let bytes = screen::input_mode_preamble(state.parser.screen());
                (None, (!bytes.is_empty()).then_some(bytes))
            }
        };
        let (events, receiver) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        let subscriber = state.next_subscriber;
        state.next_subscriber += 1;
        state.subscribers.push(Subscriber {
            id: subscriber,
            events,
            backlog: Arc::clone(&backlog),
            overflowed: false,
        });
        Some(Attached {
            subscriber,
            replay,
            preamble,
            events: receiver,
            backlog,
        })
    }

    /// Atomically cuts a visible-snapshot replay and swaps in a fresh event channel for an
    /// overflowed subscriber so live streaming resumes without gaps or duplicates.
    pub(crate) fn resync_visible_snapshot(
        &self,
        subscriber_id: u64,
        scrollback_lines: usize,
    ) -> Option<(
        Replay,
        mpsc::UnboundedReceiver<StreamEvent>,
        Arc<AtomicUsize>,
    )> {
        let mut state = self.state();
        if state.exited {
            return None;
        }
        if !state.subscribers.iter().any(|s| s.id == subscriber_id) {
            return None;
        }
        let regions = state.scroll_regions;
        let replay = screen::serialize_replay(&mut state.parser, &regions, Some(scrollback_lines));
        let (events, receiver) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        if let Some(sub) = state.subscribers.iter_mut().find(|s| s.id == subscriber_id) {
            sub.events = events;
            sub.backlog = Arc::clone(&backlog);
            sub.overflowed = false;
        }
        Some((replay, receiver, backlog))
    }

    /// The last screen of a terminal that ended.
    #[cfg(unix)]
    pub(super) fn final_screen(&self, scrollback_lines: usize) -> Option<Replay> {
        let mut state = self.state();
        let regions = state.scroll_regions;
        state
            .exited
            .then(|| screen::serialize_replay(&mut state.parser, &regions, Some(scrollback_lines)))
    }

    #[cfg(test)]
    pub(super) fn set_max_backlog(&self, bytes: usize) {
        self.max_backlog.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn detach(&self, subscriber: u64) {
        self.state()
            .subscribers
            .retain(|candidate| candidate.id != subscriber);
    }

    pub(crate) fn release_owner(&self, owner: u64) {
        let mut state = self.state();
        if state.size_owner == Some(owner) {
            state.size_owner = None;
        }
        if state.palette_owner == Some(owner) {
            state.palette_owner = None;
        }
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub(crate) fn exit_code(&self) -> Option<i32> {
        self.state().exit_code
    }

    pub(crate) fn wait_exited(&self) -> watch::Receiver<bool> {
        self.exited.subscribe()
    }

    pub(crate) fn write_input(&self, data: &[u8]) {
        if data.is_empty() || self.state().exited {
            return;
        }
        if matches!(data, b"\x03" | b"\x1b") {
            self.update_activity(Tracker::interrupt);
        }
        match &self.backend {
            Backend::Pty { input, .. } => {
                let _ = input.send(data.to_vec());
            }
            #[cfg(unix)]
            Backend::Host(controller) => controller.input(data),
        }
    }

    /// Upstream `applyTerminalSize`: `claim` (also an absent intent) takes the size, an
    /// `update` applies only from the connection that last claimed it.
    pub(crate) fn apply_size(
        &self,
        owner: u64,
        rows: u32,
        cols: u32,
        intent: Option<TerminalSizeIntent>,
    ) -> bool {
        let (Ok(rows), Ok(cols)) = (u16::try_from(rows), u16::try_from(cols)) else {
            return false;
        };
        let (Some(rows), Some(cols)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) else {
            return false;
        };
        let mut state = self.state();
        match intent.unwrap_or(TerminalSizeIntent::Claim) {
            TerminalSizeIntent::Update
                if state.size_owner.is_some() && state.size_owner != Some(owner) =>
            {
                return false;
            }
            TerminalSizeIntent::Update => {}
            TerminalSizeIntent::Claim => state.size_owner = Some(owner),
        }
        if state.exited || state.parser.screen().size() == (rows, cols) {
            return true;
        }
        state.parser.set_size(rows, cols);
        state.scroll_regions.set_size(rows.get());
        match &self.backend {
            Backend::Pty { master, .. } => {
                let _ = master
                    .lock()
                    .expect("terminal pty poisoned")
                    .resize(PtySize {
                        rows: rows.get(),
                        cols: cols.get(),
                        pixel_width: 0,
                        pixel_height: 0,
                    });
            }
            #[cfg(unix)]
            Backend::Host(controller) => controller.request(&host::Request::Resize {
                rows: rows.get(),
                cols: cols.get(),
            }),
        }
        true
    }

    /// Upstream palette ownership: `claim` (or absent intent) takes ownership and updates
    /// OSC query colors; `update` applies only from the current owner (or when unowned).
    pub(crate) fn apply_palette(
        &self,
        owner: u64,
        colors: &TerminalDefaultColors,
        intent: Option<TerminalSizeIntent>,
    ) -> bool {
        let mut state = self.state();
        match intent.unwrap_or(TerminalSizeIntent::Claim) {
            TerminalSizeIntent::Update
                if state.palette_owner.is_some() && state.palette_owner != Some(owner) =>
            {
                return false;
            }
            TerminalSizeIntent::Update => {}
            TerminalSizeIntent::Claim => state.palette_owner = Some(owner),
        }
        state.parser.callbacks_mut().palette = Palette::resolve(Some(colors));
        #[cfg(unix)]
        if let Backend::Host(controller) = &self.backend {
            controller.request(&host::Request::Palette {
                colors: colors.clone(),
            });
        }
        true
    }

    pub(crate) fn capture(&self) -> Vec<String> {
        screen::capture_lines(self.state().parser.screen_mut())
    }

    /// Waits until the program printed something, which means a shell takes input.
    pub(crate) async fn wait_output(&self, timeout: Duration) {
        let Some(mut attached) = self.attach(None) else {
            return;
        };
        if self.capture().iter().all(|line| line.trim().is_empty()) {
            let _ = tokio::time::timeout(timeout, attached.events.recv()).await;
        }
        self.detach(attached.subscriber);
    }

    pub(crate) fn has_exited(&self) -> bool {
        *self.exited.borrow()
    }

    async fn wait_exit(&self, timeout: Duration) -> bool {
        let mut exited = self.exited.subscribe();
        tokio::time::timeout(timeout, exited.wait_for(|exited| *exited))
            .await
            .is_ok()
    }

    /// Hangs up the terminal (node-pty's `kill`), then force-kills a program that ignores
    /// it, and waits for the session to finish (upstream `killAndWait`).
    pub(crate) async fn kill_and_wait(&self) {
        if self.has_exited() || self.is_released() {
            return;
        }
        let killer = match &self.backend {
            Backend::Pty { killer, .. } => killer,
            // The host does the same with its own child.
            #[cfg(unix)]
            Backend::Host(controller) => {
                controller.request(&host::Request::Kill);
                self.wait_exit(KILL_WAIT).await;
                return;
            }
        };
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            let _ = paseo_core::process::signal_process_group(pid, false);
        }
        let _ = killer.lock().expect("terminal killer poisoned").kill();
        if self.wait_exit(KILL_GRACE).await {
            return;
        }
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            let _ = paseo_core::process::signal_process_group(pid, true);
            let _ = paseo_core::process::signal_process(pid, true);
        }
        self.wait_exit(FORCE_KILL_GRACE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{humanize_process_title, process_title};

    #[test]
    fn process_titles_use_basenames() {
        assert_eq!(
            process_title("/usr/bin/env", &["FOO=/a/b".into(), "'/x/y z'".into()]).as_deref(),
            Some("y z'")
        );
        assert_eq!(process_title("claude", &[]).as_deref(), Some("claude"));
        assert_eq!(process_title("/bin/zsh", &[]).as_deref(), Some("zsh"));
        assert_eq!(humanize_process_title("-zsh").as_deref(), Some("zsh"));
        assert_eq!(
            humanize_process_title("/usr/bin/env FOO=1 /opt/bin/node app.js").as_deref(),
            Some("node app.js")
        );
        assert_eq!(process_title(" ", &[]), None);
    }
}
