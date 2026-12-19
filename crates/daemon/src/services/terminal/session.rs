//! One PTY-backed terminal (upstream `terminal.ts` `createTerminal`): the process, the screen
//! model every byte of output passes through, and the live subscribers of that output.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{TerminalDefaultColors, TerminalSizeIntent};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::screen::{self, Callbacks, Palette, Replay};

/// Upstream `TERMINAL_TITLE_DEBOUNCE_MS`.
const TITLE_DEBOUNCE: Duration = Duration::from_millis(150);
/// Output still in flight when the process exits belongs to the terminal.
const EXIT_DRAIN: Duration = Duration::from_millis(200);
/// Upstream `MAX_CLIENT_BUFFERED_BYTES`: a viewer this far behind is detached.
const MAX_SUBSCRIBER_BACKLOG: usize = 4 * 1024 * 1024;
const READ_BUFFER_BYTES: usize = 64 * 1024;
/// Upstream `killAndWait` defaults.
const KILL_GRACE: Duration = Duration::from_secs(2);
const FORCE_KILL_GRACE: Duration = Duration::from_secs(1);

/// Upstream `RUNTIME_CONTROL_ENV_KEYS` (`paseo-env.ts`) plus the daemon password, which no
/// process the daemon starts may inherit.
const STRIPPED_ENV: &[&str] = &[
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
}

/// What a stream subscriber receives after its replay cut.
#[derive(Debug)]
pub(crate) enum StreamEvent {
    Output(Vec<u8>),
    Exit,
    /// The subscriber fell more than [`MAX_SUBSCRIBER_BACKLOG`] bytes behind.
    Overflow,
}

pub(crate) struct Attached {
    pub(crate) subscriber: u64,
    pub(crate) replay: Option<Replay>,
    pub(crate) events: mpsc::UnboundedReceiver<StreamEvent>,
    /// Bytes sent to `events` and not yet received.
    pub(crate) backlog: Arc<AtomicUsize>,
}

pub(super) enum PtyEvent {
    Output(Vec<u8>),
    ReaderClosed,
    Exited,
}

struct Subscriber {
    id: u64,
    events: mpsc::UnboundedSender<StreamEvent>,
    backlog: Arc<AtomicUsize>,
}

struct State {
    parser: vt100::Parser<Callbacks>,
    /// The start of a UTF-8 sequence the next read completes.
    carry: Vec<u8>,
    title: Option<String>,
    /// A title set by rename; OSC titles no longer apply (upstream `titleMode`).
    manual_title: bool,
    exited: bool,
    subscribers: Vec<Subscriber>,
    next_subscriber: u64,
    /// The connection whose `claim` resize owns the size (upstream size ownership).
    size_owner: Option<u64>,
}

pub(crate) struct TerminalSession {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) cwd: String,
    pub(crate) workspace_id: String,
    pub(crate) created_at: String,
    state: Mutex<State>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    exited: watch::Sender<bool>,
}

/// Upstream `resolveDefaultTerminalShell`.
fn default_shell() -> String {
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

/// Upstream `normalizeProcessTitle`: whitespace collapsed and path-like tokens shortened to
/// their basename.
fn process_title(command: &str, args: &[String]) -> Option<String> {
    let joined = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let normalized = joined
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
        .collect::<Vec<_>>()
        .join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

impl TerminalSession {
    /// Starts the process on a new PTY. The returned receiver feeds [`Self::run`].
    pub(super) fn spawn(
        options: SpawnOptions,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<PtyEvent>), String> {
        let cwd = Path::new(&options.cwd);
        if !cwd.is_dir() {
            return Err(format!("cwd does not exist: {}", options.cwd));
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
        builder.env("TERM", "xterm-256color");
        builder.env("TERM_PROGRAM", "kitty");
        builder.env("COLORFGBG", palette.color_fg_bg());
        builder.env("PASEO_WORKSPACE_ID", &options.workspace_id);
        builder.env("PASEO_TERMINAL_ID", &options.id);

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: options.rows,
                cols: options.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| error.to_string())?;
        let mut child = pair
            .slave
            .spawn_command(builder)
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
                let _ = child.wait();
                let _ = events.send(PtyEvent::Exited);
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

        let title = options
            .command
            .as_deref()
            .and_then(|command| process_title(command, &options.args));
        let rows = NonZeroU16::new(options.rows).unwrap_or(NonZeroU16::MIN);
        let cols = NonZeroU16::new(options.cols).unwrap_or(NonZeroU16::MIN);
        let session = Arc::new(Self {
            id: options.id,
            name: options.name,
            cwd: options.cwd,
            workspace_id: options.workspace_id,
            created_at: options.created_at,
            state: Mutex::new(State {
                parser: vt100::Parser::new_with_callbacks(
                    rows,
                    cols,
                    screen::SCROLLBACK_LINES,
                    Callbacks::new(palette),
                ),
                carry: Vec::new(),
                title,
                manual_title: false,
                exited: false,
                subscribers: Vec::new(),
                next_subscriber: 0,
                size_owner: None,
            }),
            input,
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            pid,
            exited: watch::channel(false).0,
        });
        Ok((session, receiver))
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
                    Some(PtyEvent::Exited) => {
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
            let callbacks = state.parser.callbacks_mut();
            let replies = callbacks.take_replies();
            let title = callbacks.take_title();
            let title = (!state.manual_title)
                .then_some(title)
                .flatten()
                .map(|title| (!title.trim().is_empty()).then_some(title));
            state.subscribers.retain(|subscriber| {
                let backlog = subscriber.backlog.fetch_add(data.len(), Ordering::SeqCst);
                if backlog + data.len() > MAX_SUBSCRIBER_BACKLOG {
                    let _ = subscriber.events.send(StreamEvent::Overflow);
                    return false;
                }
                subscriber
                    .events
                    .send(StreamEvent::Output(data.clone()))
                    .is_ok()
            });
            (replies, title)
        };
        if !replies.is_empty() {
            let _ = self.input.send(replies);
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
        true
    }

    /// Registers a stream subscriber. The replay (when asked for, with at most that many
    /// history lines) and the live output after it are cut under one lock, so no output is
    /// lost or repeated between them. `None` once the terminal has exited.
    pub(crate) fn attach(&self, replay: Option<Option<usize>>) -> Option<Attached> {
        let mut state = self.state();
        if state.exited {
            return None;
        }
        let replay = replay.map(|lines| screen::serialize_replay(state.parser.screen_mut(), lines));
        let (events, receiver) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        let subscriber = state.next_subscriber;
        state.next_subscriber += 1;
        state.subscribers.push(Subscriber {
            id: subscriber,
            events,
            backlog: Arc::clone(&backlog),
        });
        Some(Attached {
            subscriber,
            replay,
            events: receiver,
            backlog,
        })
    }

    pub(crate) fn detach(&self, subscriber: u64) {
        self.state()
            .subscribers
            .retain(|candidate| candidate.id != subscriber);
    }

    pub(crate) fn write_input(&self, data: &[u8]) {
        if data.is_empty() || self.state().exited {
            return;
        }
        let _ = self.input.send(data.to_vec());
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
            TerminalSizeIntent::Update if state.size_owner != Some(owner) => return false,
            TerminalSizeIntent::Update => {}
            TerminalSizeIntent::Claim => state.size_owner = Some(owner),
        }
        if state.exited || state.parser.screen().size() == (rows, cols) {
            return true;
        }
        state.parser.set_size(rows, cols);
        let _ = self
            .master
            .lock()
            .expect("terminal pty poisoned")
            .resize(PtySize {
                rows: rows.get(),
                cols: cols.get(),
                pixel_width: 0,
                pixel_height: 0,
            });
        true
    }

    /// Upstream palette messages: OSC color queries and `COLORFGBG`-style scheme reports
    /// answer with the latest client palette.
    pub(crate) fn set_palette(&self, colors: &TerminalDefaultColors) {
        self.state().parser.callbacks_mut().palette = Palette::resolve(Some(colors));
    }

    pub(crate) fn capture(&self) -> Vec<String> {
        screen::capture_lines(self.state().parser.screen_mut())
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
        if self.has_exited() {
            return;
        }
        let _ = self.killer.lock().expect("terminal killer poisoned").kill();
        if self.wait_exit(KILL_GRACE).await {
            return;
        }
        if let Some(pid) = self.pid {
            let _ = paseo_core::process::signal_process(pid, true);
        }
        self.wait_exit(FORCE_KILL_GRACE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::process_title;

    #[test]
    fn process_titles_use_basenames() {
        assert_eq!(
            process_title("/usr/bin/env", &["FOO=/a/b".into(), "'/x/y z'".into()]).as_deref(),
            Some("env FOO=b y z'")
        );
        assert_eq!(process_title("claude", &[]).as_deref(), Some("claude"));
        assert_eq!(process_title(" ", &[]), None);
    }
}
