//! The process a terminal lives in, so that it outlives the daemon (upstream's terminal worker).
//!
//! Upstream runs every terminal of a home in one worker. Here each terminal has a
//! `paseo-rs terminal-host` process of its own: it holds the PTY and the screen, listens on a
//! Unix socket named by a record in the home, and serves one daemon at a time. Losing the
//! daemon changes nothing for the program; the next daemon reads the records, connects, and
//! starts from a replay of the screen.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as blocking};
use std::time::{Duration, Instant};

use paseo_core::private_files::{
    ensure_private_directory, shared_private_directory, write_private_file_atomic,
};
use paseo_core::process::process_exists;
use paseo_protocol::{TerminalActivity, TerminalDefaultColors};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

use super::processes::Programs;
use super::screen::SCROLLBACK_LINES;
use super::session::{
    Identity, KILL_WAIT, PtyEvent, STRIPPED_ENV, Start, StreamEvent, TerminalSession,
};

/// Raised when a frame, request or event changes shape. A daemon only takes back terminals of
/// its own protocol; it can end those of any other, because [`Request::Kill`] never changes.
const PROTOCOL: u32 = 1;
/// A cold start of the executable included.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the last output may take to reach the daemon once the program ended.
const EXIT_FLUSH: Duration = Duration::from_secs(5);
/// How long a host may take to exit after its program ended.
const EXIT_WAIT: Duration = Duration::from_secs(1);
/// How often a host without a daemon checks that its home still exists.
const HOME_CHECK: Duration = Duration::from_secs(60);

const CONTROL: u8 = 0;
const DATA: u8 = 1;

/// Where the hosts of a home are recorded.
fn directory(home: &Path) -> PathBuf {
    home.join("terminal-hosts")
}

/// What starts the hosts of this daemon.
#[derive(Clone, Debug)]
pub(crate) struct Program {
    executable: PathBuf,
    directory: PathBuf,
}

impl Program {
    pub(super) fn new(executable: PathBuf, home: &Path) -> Self {
        Self {
            executable,
            directory: directory(home),
        }
    }
}

/// What a host needs to start its terminal, sent on its standard input.
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub(super) identity: Identity,
    pub(super) argv: Vec<String>,
    pub(super) env: Vec<(String, String)>,
    pub(super) rows: u16,
    pub(super) cols: u16,
    pub(super) default_colors: Option<TerminalDefaultColors>,
    pub(super) title: Option<String>,
}

/// What a host prints once it listens, or cannot.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Started {
    Socket(PathBuf),
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct Record {
    protocol: u32,
    pid: u32,
    socket: PathBuf,
}

/// What the next daemon needs to know about the terminal beside its screen.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct HostState {
    pub(super) identity: Identity,
    pub(super) pid: Option<u32>,
    pub(super) rows: u16,
    pub(super) cols: u16,
    pub(super) title: Option<String>,
    pub(super) manual_title: bool,
    pub(super) activity: Option<TerminalActivity>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum Request {
    Resize { rows: u16, cols: u16 },
    Palette { colors: TerminalDefaultColors },
    Title { title: String },
    Activity { activity: Option<TerminalActivity> },
    Kill,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Event {
    /// Comes first, followed by a replay of the screen as data.
    State(Box<HostState>),
    Exit {
        code: Option<i32>,
    },
}

/// A frame is the length of its payload, its kind and the payload.
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("terminal frame fits its length");
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    frame
}

fn control(message: &impl Serialize) -> Vec<u8> {
    frame(
        CONTROL,
        &serde_json::to_vec(message).expect("terminal message serializes"),
    )
}

fn frame_header(header: [u8; 5]) -> (usize, u8) {
    let [a, b, c, d, kind] = header;
    (u32::from_be_bytes([a, b, c, d]) as usize, kind)
}

fn read_frame(stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    stream.read_exact(&mut header)?;
    let (length, kind) = frame_header(header);
    let mut payload = Vec::new();
    if stream.take(length as u64).read_to_end(&mut payload)? < length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok((kind, payload))
}

async fn read_frame_async(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    stream.read_exact(&mut header).await?;
    let (length, kind) = frame_header(header);
    let mut payload = Vec::new();
    if stream.take(length as u64).read_to_end(&mut payload).await? < length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok((kind, payload))
}

// ---------------------------------------------------------------------------
// Daemon side
// ---------------------------------------------------------------------------

/// A host that answered with its terminal.
pub(super) struct Connection {
    stream: UnixStream,
    pub(super) state: HostState,
    pub(super) replay: Vec<u8>,
}

enum Outgoing {
    Frame(Vec<u8>),
    Detach,
}

/// The daemon's end of a connection.
pub(super) struct Controller {
    outgoing: blocking::Sender<Outgoing>,
    detached: Arc<AtomicBool>,
}

impl Controller {
    pub(super) fn input(&self, data: &[u8]) {
        let _ = self.outgoing.send(Outgoing::Frame(frame(DATA, data)));
    }

    pub(super) fn request(&self, request: &Request) {
        let _ = self.outgoing.send(Outgoing::Frame(control(request)));
    }

    /// Lets go of the terminal once everything sent so far went out.
    pub(super) fn detach(&self) {
        self.detached.store(true, Ordering::SeqCst);
        let _ = self.outgoing.send(Outgoing::Detach);
    }

    pub(super) fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }
}

impl Connection {
    /// Moves the traffic onto threads, as a PTY of the daemon's own has.
    pub(super) fn run(
        stream: UnixStream,
    ) -> io::Result<(Controller, mpsc::UnboundedReceiver<PtyEvent>)> {
        let mut reader = stream.try_clone()?;
        let mut writer = stream;
        let (outgoing, frames) = blocking::channel();
        let detached = Arc::new(AtomicBool::new(false));
        let (events, receiver) = mpsc::unbounded_channel();
        let released = Arc::clone(&detached);
        std::thread::Builder::new()
            .name("paseo-terminal-read".into())
            .spawn(move || {
                let code = loop {
                    match read_frame(&mut reader) {
                        Ok((DATA, bytes)) => {
                            if events.send(PtyEvent::Output(bytes)).is_err() {
                                return;
                            }
                        }
                        Ok((_, message)) => {
                            if let Ok(Event::Exit { code }) = serde_json::from_slice(&message) {
                                break code;
                            }
                        }
                        Err(_) if released.load(Ordering::SeqCst) => return,
                        // The host is gone, and its terminal with it.
                        Err(_) => break None,
                    }
                };
                let _ = events.send(PtyEvent::ReaderClosed);
                let _ = events.send(PtyEvent::Exited(code));
            })?;
        std::thread::Builder::new()
            .name("paseo-terminal-write".into())
            .spawn(move || {
                for outgoing in frames {
                    let Outgoing::Frame(frame) = outgoing else {
                        break;
                    };
                    if writer.write_all(&frame).is_err() {
                        return;
                    }
                }
                let _ = writer.shutdown(std::net::Shutdown::Both);
            })?;
        Ok((Controller { outgoing, detached }, receiver))
    }

    pub(super) fn into_parts(self) -> (UnixStream, HostState, Vec<u8>) {
        (self.stream, self.state, self.replay)
    }
}

fn connect(socket: &Path) -> io::Result<Connection> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let (_, state) = read_frame(&mut stream)?;
    let Event::State(state) = serde_json::from_slice(&state)? else {
        return Err(io::ErrorKind::ConnectionRefused.into());
    };
    let (_, replay) = read_frame(&mut stream)?;
    stream.set_read_timeout(None)?;
    Ok(Connection {
        stream,
        state: *state,
        replay,
    })
}

/// Starts a terminal in a process of its own.
pub(super) fn launch(program: &Program, launch: &Launch) -> Result<Connection, String> {
    ensure_private_directory(&program.directory).map_err(|error| error.to_string())?;
    let mut command = Command::new(&program.executable);
    command
        .args(["terminal-host", &PROTOCOL.to_string()])
        .arg(&program.directory)
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in STRIPPED_ENV {
        command.env_remove(key);
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let (reply, started) = blocking::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = reply.send(line);
    });
    // A host that ended before reading everything says why, or says nothing.
    let _ = serde_json::to_writer(&mut stdin, launch);
    drop(stdin);
    let connection = started
        .recv_timeout(START_TIMEOUT)
        .map_err(|_| "timed out".to_owned())
        .and_then(|line| match serde_json::from_str(&line) {
            Ok(Started::Socket(socket)) => connect(&socket).map_err(|error| error.to_string()),
            Ok(Started::Error(error)) => Err(error),
            Err(_) => Err("it ended without an answer".to_owned()),
        });
    if connection.is_err() {
        let _ = child.kill();
    }
    std::thread::spawn(move || child.wait());
    connection
}

fn records(directory: &Path) -> Vec<(PathBuf, Record)> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|path| {
            let record = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some((path, record))
        })
        .collect()
}

/// Whether nothing listens there any more, such as after a reboot.
fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    )
}

fn forget(path: &Path, record: &Record) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(&record.socket);
    let _ = std::fs::remove_file(closing(path));
}

/// Beside the record of a terminal that was asked to end and is not known to have: no daemon
/// takes it back, and each start and stop tries again (upstream's closing records).
fn closing(record: &Path) -> PathBuf {
    record.with_extension("closing")
}

pub(super) fn mark_closing(home: &Path, id: &str) {
    let record = directory(home).join(format!("{id}.json"));
    if record.exists() {
        let _ = write_private_file_atomic(&closing(&record), b"");
    }
}

/// A terminal that may still run although it was asked to end.
#[derive(Debug, Serialize)]
pub struct UnconfirmedTerminal {
    pub pid: u32,
    pub role: &'static str,
    pub reason: &'static str,
    pub detail: String,
}

impl UnconfirmedTerminal {
    fn new(pid: u32, detail: String) -> Self {
        Self {
            pid,
            role: "terminal",
            reason: "still running",
            detail,
        }
    }
}

/// The terminals of this home whose end nobody could confirm.
pub(super) fn unconfirmed(home: &Path) -> Vec<UnconfirmedTerminal> {
    records(&directory(home))
        .into_iter()
        .filter(|(path, record)| closing(path).exists() && process_exists(record.pid))
        .map(|(_, record)| UnconfirmedTerminal::new(record.pid, "it did not end when asked".into()))
        .collect()
}

/// Ends the terminal of a record, whichever version of Paseo started it, and the programs in it.
/// Returns what may still run.
fn end(path: &Path, record: &Record) -> Vec<UnconfirmedTerminal> {
    let mut programs = None;
    let ended = UnixStream::connect(&record.socket).and_then(|mut stream| {
        // Only a host that answers proves that the pid is still its own.
        programs = Some(Programs::below(record.pid));
        stream.set_read_timeout(Some(KILL_WAIT))?;
        stream.write_all(&control(&Request::Kill))?;
        // The host closes the connection once its program ended, and exits.
        io::copy(&mut stream, &mut io::sink())?;
        let deadline = Instant::now() + EXIT_WAIT;
        while process_exists(record.pid) {
            if Instant::now() > deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    });
    let mut running = programs.map(Programs::finish).unwrap_or_default();
    let failure = match ended {
        Err(error) if !is_gone(&error) => error,
        _ => {
            forget(path, record);
            return running;
        }
    };
    let _ = write_private_file_atomic(&closing(path), b"");
    let detail = match failure.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            "it did not end when asked".to_owned()
        }
        _ => failure.to_string(),
    };
    running.push(UnconfirmedTerminal::new(record.pid, detail));
    running
}

fn end_all(records: Vec<(PathBuf, Record)>) -> Vec<UnconfirmedTerminal> {
    std::thread::scope(|scope| {
        let ending: Vec<_> = records
            .iter()
            .map(|(path, record)| scope.spawn(move || end(path, record)))
            .collect();
        ending
            .into_iter()
            .filter_map(|ending| ending.join().ok())
            .flatten()
            .collect()
    })
}

/// Connects to every terminal an earlier daemon of this home left running, oldest first.
pub(super) fn surviving(home: &Path) -> Vec<Connection> {
    let mut connections = Vec::new();
    let (ending, running): (Vec<_>, Vec<_>) = records(&directory(home))
        .into_iter()
        .partition(|(path, _)| closing(path).exists());
    for terminal in end_all(ending) {
        tracing::warn!(pid = terminal.pid, detail = %terminal.detail, "Cannot end a terminal");
    }
    for (path, record) in running {
        if record.protocol != PROTOCOL {
            tracing::warn!(
                pid = record.pid,
                protocol = record.protocol,
                "Leaving a terminal of another Paseo version alone"
            );
            continue;
        }
        match connect(&record.socket) {
            Ok(connection) => connections.push(connection),
            Err(error) if is_gone(&error) => forget(&path, &record),
            Err(error) => {
                tracing::warn!(pid = record.pid, %error, "Cannot reach a running terminal");
            }
        }
    }
    connections.sort_by(|a, b| {
        let created = |connection: &Connection| connection.state.identity.created_at.clone();
        created(a).cmp(&created(b))
    });
    connections
}

/// Ends the terminals that no daemon of this home holds (upstream `closeLeftoverTerminals`),
/// and returns those that may still run.
pub fn close_leftover_terminals(home: &Path) -> Vec<UnconfirmedTerminal> {
    end_all(records(&directory(home)))
}

// ---------------------------------------------------------------------------
// Host side
// ---------------------------------------------------------------------------

/// The files that lead to a host, for as long as it runs.
struct Published {
    record: PathBuf,
    socket: PathBuf,
}

impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.record);
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(closing(&self.record));
    }
}

/// Listens beside the record, or in a shorter directory when the path does not fit a socket
/// address or the home cannot hold sockets (upstream `listenOnTerminalWorkerSocket`).
fn listen(directory: &Path, name: &str) -> Result<(tokio::net::UnixListener, PathBuf), String> {
    let name = format!("{name}.sock");
    let mut failure = String::new();
    for candidate in [
        Ok(directory.to_owned()),
        shared_private_directory(&std::env::temp_dir()),
        shared_private_directory(Path::new("/tmp")),
    ] {
        let bound = candidate.and_then(|directory| {
            let socket = directory.join(&name);
            Ok((tokio::net::UnixListener::bind(&socket)?, socket))
        });
        match bound {
            Ok(bound) => return Ok(bound),
            Err(error) => failure = error.to_string(),
        }
    }
    Err(format!("cannot listen for the daemon: {failure}"))
}

struct Running {
    session: Arc<TerminalSession>,
    events: mpsc::UnboundedReceiver<PtyEvent>,
    listener: tokio::net::UnixListener,
    published: Published,
}

fn start(protocol: &str, directory: &Path) -> Result<Running, String> {
    if protocol != PROTOCOL.to_string() {
        return Err(format!("unsupported terminal protocol {protocol}"));
    }
    let launch: Launch =
        serde_json::from_reader(io::stdin().lock()).map_err(|error| error.to_string())?;
    let id = launch.identity.id.clone();
    // Enough to tell terminals apart, and short enough for a socket address.
    let name = id.get(..18).unwrap_or(&id);
    let (listener, socket) = listen(directory, name)?;
    let published = Published {
        record: directory.join(format!("{id}.json")),
        socket,
    };
    let (session, events) = TerminalSession::start(Start::of(launch), broadcast::channel(1).0)?;
    let record = Record {
        protocol: PROTOCOL,
        pid: std::process::id(),
        socket: published.socket.clone(),
    };
    write_private_file_atomic(
        &published.record,
        serde_json::to_vec(&record).expect("record serializes"),
    )
    .map_err(|error| error.to_string())?;
    Ok(Running {
        session,
        events,
        listener,
        published,
    })
}

/// Runs `terminal-host`: one terminal, until its program ends.
pub fn run_terminal_host(protocol: &str, directory: &Path) -> ExitCode {
    // A Ctrl+C or hangup meant for the daemon must not reach the terminal.
    let _ = paseo_core::process::start_session();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            answer(&Started::Error(error.to_string()));
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        match start(protocol, directory) {
            Ok(running) => {
                answer(&Started::Socket(running.published.socket.clone()));
                running.serve().await;
                ExitCode::SUCCESS
            }
            Err(error) => {
                answer(&Started::Error(error));
                ExitCode::FAILURE
            }
        }
    })
}

fn answer(started: &Started) {
    let line = serde_json::to_string(started).expect("answer serializes");
    let _ = writeln!(io::stdout(), "{line}");
}

impl Running {
    async fn serve(self) {
        let Self {
            session,
            events,
            listener,
            published,
        } = self;
        let mut exited = session.wait_exited();
        let running = Arc::clone(&session);
        tokio::spawn(async move {
            Arc::clone(&running).run(events, || {}).await;
            running.finish();
        });
        let mut daemon: Option<tokio::task::JoinHandle<()>> = None;
        let mut home_check = tokio::time::interval(HOME_CHECK);
        loop {
            tokio::select! {
                _ = exited.wait_for(|exited| *exited) => break,
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        // The home belongs to one daemon: a new one replaces the last.
                        if let Some(previous) = daemon.take() {
                            previous.abort();
                        }
                        daemon = Some(tokio::spawn(serve_daemon(Arc::clone(&session), stream)));
                    }
                }
                _ = home_check.tick() => {
                    let unreachable = daemon.as_ref().is_none_or(|daemon| daemon.is_finished())
                        && !published.record.exists();
                    if unreachable {
                        session.kill_and_wait().await;
                        break;
                    }
                }
            }
        }
        if let Some(daemon) = daemon {
            let _ = tokio::time::timeout(EXIT_FLUSH, daemon).await;
        }
    }
}

async fn serve_daemon(session: Arc<TerminalSession>, stream: tokio::net::UnixStream) {
    let (mut reader, mut writer) = stream.into_split();
    let exit = |session: &TerminalSession| {
        control(&Event::Exit {
            code: session.exit_code(),
        })
    };
    let Some(mut attached) = session.attach(Some(None)) else {
        let _ = writer.write_all(&exit(&session)).await;
        return;
    };
    let sent = async {
        let state = control(&Event::State(Box::new(session.host_state())));
        writer.write_all(&state).await?;
        let replay = attached.replay.take().map(|replay| replay.data);
        let replay = frame(DATA, &replay.unwrap_or_default());
        writer.write_all(&replay).await?;
        while let Some(event) = attached.events.recv().await {
            match event {
                StreamEvent::Output(bytes) => {
                    attached.backlog.fetch_sub(bytes.len(), Ordering::SeqCst);
                    writer.write_all(&frame(DATA, &bytes)).await?;
                }
                StreamEvent::Exit => {
                    writer.write_all(&exit(&session)).await?;
                    break;
                }
                // The daemon hung. Rather than hold all of its output here, start over from
                // the screen, as upstream does when a daemon reconnects.
                StreamEvent::Overflow => {
                    let title = session.host_state();
                    let live =
                        session.resync_visible_snapshot(attached.subscriber, SCROLLBACK_LINES);
                    let ended = live.is_none();
                    let replay = if let Some((replay, events, backlog)) = live {
                        (attached.events, attached.backlog) = (events, backlog);
                        replay
                    } else if let Some(replay) = session.final_screen(SCROLLBACK_LINES) {
                        replay
                    } else {
                        break;
                    };
                    let mut data = b"\x1bc".to_vec();
                    if let Some(title) = title.title.filter(|_| !title.manual_title) {
                        let title: String = title.chars().filter(|c| !c.is_control()).collect();
                        data.extend_from_slice(format!("\x1b]2;{title}\x07").as_bytes());
                    }
                    data.extend_from_slice(&replay.data);
                    writer.write_all(&frame(DATA, &data)).await?;
                    if ended {
                        writer.write_all(&exit(&session)).await?;
                        break;
                    }
                }
            }
        }
        io::Result::Ok(())
    };
    let received = async {
        while let Ok((kind, payload)) = read_frame_async(&mut reader).await {
            if kind == DATA {
                session.write_input(&payload);
            } else if let Ok(request) = serde_json::from_slice(&payload) {
                obey(&session, request);
            }
        }
    };
    tokio::select! {
        _ = sent => {}
        () = received => {}
    }
    session.detach(attached.subscriber);
}

fn obey(session: &Arc<TerminalSession>, request: Request) {
    match request {
        Request::Resize { rows, cols } => {
            session.apply_size(0, rows.into(), cols.into(), None);
        }
        Request::Palette { colors } => {
            session.apply_palette(0, &colors, None);
        }
        Request::Title { title } => {
            session.set_title(&title);
        }
        Request::Activity { activity } => session.restore_activity(activity),
        Request::Kill => {
            let session = Arc::clone(session);
            tokio::spawn(async move { session.kill_and_wait().await });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;

    #[tokio::test]
    async fn a_daemon_that_fell_behind_starts_over_from_the_screen() {
        falls_behind("; read x").await;
    }

    #[tokio::test]
    async fn a_daemon_that_fell_behind_still_gets_the_end_of_the_program() {
        falls_behind("; exit 3").await;
    }

    async fn falls_behind(then: &str) {
        let dir = tempfile::tempdir().unwrap();
        let launch = Launch {
            identity: Identity {
                id: "behind".into(),
                name: "test".into(),
                cwd: dir.path().to_string_lossy().into_owned(),
                workspace_id: "w".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                is_script: false,
                activity_token: "t".into(),
            },
            argv: [
                "/bin/sh",
                "-c",
                &format!("yes 0123456789 | head -n 200000; printf '\\033]2;done\\007end'{then}"),
            ]
            .map(str::to_owned)
            .to_vec(),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            rows: 5,
            cols: 40,
            default_colors: None,
            title: None,
        };
        let (session, events) =
            TerminalSession::start(Start::of(launch), broadcast::channel(1).0).unwrap();
        session.set_max_backlog(256 * 1024);
        let ends = then.contains("exit");
        let running = Arc::clone(&session);
        tokio::spawn(async move {
            Arc::clone(&running).run(events, || {}).await;
            running.finish();
        });
        let (daemon, host) = tokio::net::UnixStream::pair().unwrap();
        tokio::spawn(serve_daemon(Arc::clone(&session), host));
        let printed = |session: &TerminalSession| session.capture().last().cloned();
        tokio::time::timeout(Duration::from_secs(60), async {
            while printed(&session).as_deref() != Some("end") || (ends && !session.has_exited()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the program prints everything although nobody reads");

        let size = |cells| NonZeroU16::new(cells).unwrap();
        let mut screen = vt100::Parser::new(size(5), size(40), SCROLLBACK_LINES);
        let (mut reader, _writer) = daemon.into_split();
        let mut received = 0;
        tokio::time::timeout(Duration::from_secs(60), async {
            while !screen.screen().contents().ends_with("end") {
                let (kind, payload) = read_frame_async(&mut reader).await.unwrap();
                if kind == DATA {
                    received += payload.len();
                    screen.process(&payload);
                }
            }
        })
        .await
        .expect("the daemon catches up");
        // All of the output is more than 2 MB.
        assert!(received < 1_500_000, "{received}");
        if ends {
            let (kind, payload) = read_frame_async(&mut reader).await.unwrap();
            assert_eq!(kind, CONTROL);
            let event: Event = serde_json::from_slice(&payload).unwrap();
            assert!(matches!(event, Event::Exit { code: Some(3) }));
            return;
        }
        assert_eq!(
            super::super::screen::capture_lines(screen.screen_mut()),
            session.capture()
        );
        session.kill_and_wait().await;
    }
}
