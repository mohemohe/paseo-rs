//! The bridge follows the wire epoch of an agent's timeline and keeps a legacy host's permission
//! responses from blocking the control connection.
//!
//! Upstream changes the timeline's wire epoch when it rewinds an agent for a client without
//! rewind support. A bridge that was not following the timeline then (agent unselected, or
//! disconnected) sees only the new epoch on its next history read, so the rows it shows for the
//! old epoch are retired and must be replaced; a history read taken before an
//! `agent.timeline.replacement` must not be shown after it.
//!
//! The bridge connects through an in-test WebSocket relay to an in-process daemon under a
//! temporary home. The daemon performs the WebSocket handshake; the relay reads every frame in
//! both directions and can rewrite, hold, drop or inject frames. Every wait is bounded.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{ConnectionStatus, TimelineEntry, TimelineKind};
use paseo_desktop::timeline;
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, AgentTimelineRetirement,
    OptionalNullable, SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

// ---------------------------------------------------------------------------
// WebSocket frames (RFC 6455 section 5.2)
// ---------------------------------------------------------------------------

/// An unmasked server-to-client text frame.
fn text_frame(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut frame = vec![0x81];
    match bytes.len() {
        length @ 0..=125 => frame.push(length as u8),
        length @ 126..=0xFFFF => {
            frame.push(126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(bytes);
    frame
}

/// The header length (including any mask key) and total length of the complete frame at the
/// start of `bytes`, once all of it has arrived.
fn complete_frame(bytes: &[u8]) -> Option<(usize, usize)> {
    let second = *bytes.get(1)?;
    let masked = second & 0x80 != 0;
    let (header, payload) = match second & 0x7F {
        126 => (
            4,
            u16::from_be_bytes([*bytes.get(2)?, *bytes.get(3)?]) as usize,
        ),
        127 => {
            let mut length = [0_u8; 8];
            length.copy_from_slice(bytes.get(2..10)?);
            (10, usize::try_from(u64::from_be_bytes(length)).ok()?)
        }
        length => (2, length as usize),
    };
    let header = header + if masked { 4 } else { 0 };
    (bytes.len() >= header + payload).then_some((header, header + payload))
}

fn is_text(frame: &[u8]) -> bool {
    frame[0] & 0x0F == 0x1
}

// ---------------------------------------------------------------------------
// Intercepting relay
// ---------------------------------------------------------------------------

/// One bridge connection through the relay.
struct Connection {
    client: Mutex<TcpStream>,
    /// Whether the bridge subscribed to the directory on it (its events connection).
    events: AtomicBool,
}

impl Connection {
    fn write(&self, bytes: &[u8]) -> bool {
        self.client
            .lock()
            .expect("connection writer")
            .write_all(bytes)
            .is_ok()
    }
}

#[derive(Default)]
struct Script {
    offline: bool,
    project_lists: Option<std::sync::mpsc::Sender<Value>>,
    /// Replaces the epoch and entries of every `fetch_agent_timeline_response`.
    timeline: Option<(String, Value)>,
    /// Holds the next (rewritten) timeline response instead of forwarding it.
    hold_next_timeline: bool,
    held: Vec<(Arc<Connection>, Vec<u8>)>,
    /// Drops every daemon frame containing this text.
    drop_containing: Option<String>,
    /// Answers every timeline read as this host timeline, paged by the request.
    host: Option<HostTimeline>,
    /// The direction, cursor and limit of each timeline request, by request id.
    timeline_requests: BTreeMap<String, TimelineRequest>,
    /// The direction and cursor seq of each timeline read answered from `host`, in order.
    answered: Vec<(String, Option<u64>)>,
    /// Replaces the rows of `host` at these seqs.
    host_rows: BTreeMap<u64, Value>,
    /// The host's retirement operations and provider segment boundary.
    retirements: Vec<AgentTimelineRetirement>,
    active_segment_start_seq: Option<u64>,
    /// Holds every daemon frame containing one of these texts instead of forwarding it.
    hold_containing: Vec<String>,
}

/// The direction, cursor (epoch and seq) and limit of a `fetch_agent_timeline_request`.
type TimelineRequest = (String, Option<(String, u64)>, u64);

/// A host timeline with one assistant row per seq in `first..=last` of `epoch`.
#[derive(Clone)]
struct HostTimeline {
    epoch: String,
    first: u64,
    last: u64,
}

impl HostTimeline {
    /// The payload fields upstream's `fetchTimelinePage` answers a projected read with: an
    /// `after` cursor of another epoch is stale and one before the retained rows is a gap; both
    /// reset to the newest tail.
    /// A row in `rows` replaces the generated row of its seq. One whose `seqStart` is below its
    /// seq is a projected row of that earlier anchor which the seq completes: a page with the seq
    /// but not the anchor returns it ahead of its own rows, at the anchor, as upstream's
    /// `selectProjectedEntriesAfter` does.
    fn page(
        &self,
        direction: &str,
        cursor: Option<&(String, u64)>,
        limit: u64,
        rows: &BTreeMap<u64, Value>,
        retirements: &[AgentTimelineRetirement],
    ) -> Value {
        let stale = cursor.is_some_and(|(epoch, _)| *epoch != self.epoch);
        let gap = !stale
            && direction == "after"
            && cursor.is_some_and(|&(_, seq)| seq + 1 < self.first || seq > self.last);
        let reset = stale || gap;
        let (start, end) = match cursor {
            Some(&(_, seq)) if direction == "after" && !reset => {
                (seq + 1, (seq + limit).min(self.last))
            }
            _ => (
                (self.last + 1).saturating_sub(limit).max(self.first),
                self.last,
            ),
        };
        let mut carried = Vec::new();
        let mut entries = Vec::new();
        for seq in start..=end {
            if retirements
                .iter()
                .any(|cut| (cut.retire_from_seq..=cut.seq).contains(&seq))
            {
                continue;
            }
            match rows.get(&seq) {
                Some(row) if row["seqStart"].as_u64().is_some_and(|anchor| anchor < seq) => {
                    if row["seqStart"]
                        .as_u64()
                        .is_some_and(|anchor| anchor < start)
                    {
                        carried.push(row.clone());
                    }
                }
                Some(row) => entries.push(row.clone()),
                None => entries.push(timeline_row(seq, &format!("host row {seq}"))),
            }
        }
        carried.append(&mut entries);
        let entries = carried;
        let retirements: Vec<_> = retirements
            .iter()
            .filter(|cut| (start..=end).contains(&cut.seq))
            .collect();
        let empty = entries.is_empty() && retirements.is_empty();
        let cursor_at = |seq: u64| json!({ "epoch": self.epoch, "seq": seq });
        json!({
            "direction": direction,
            "epoch": self.epoch,
            "reset": reset,
            "staleCursor": stale,
            "gap": gap,
            "window": { "minSeq": self.first, "maxSeq": self.last, "nextSeq": self.last + 1 },
            "startCursor": if empty { Value::Null } else { cursor_at(start) },
            "endCursor": if empty { Value::Null } else { cursor_at(end) },
            "hasOlder": start > self.first,
            "hasNewer": end < self.last,
            "entries": entries,
            "retirements": retirements,
            "error": null
        })
    }
}

pub(super) struct Relay {
    pub(super) address: String,
    script: Arc<(Mutex<Script>, Condvar)>,
    connections: Arc<Mutex<Vec<Arc<Connection>>>>,
    /// Hello frames and `server_info` frames the relay made legacy.
    legacy_patches: Arc<AtomicUsize>,
}

const OWNED_CAPABILITY: &[u8] = b"\"owned_subscriptions\":true";
const OWNED_CAPABILITY_HIDDEN: &[u8] = b"\"owned_subscriptionX\":true";
const OWNED_FEATURE: &str = "\"ownedSubscriptions\":true";
const OWNED_FEATURE_HIDDEN: &str = "\"ownedSubscriptionX\":true";

fn replace_bytes(haystack: &mut [u8], needle: &[u8], replacement: &[u8]) -> bool {
    let Some(position) = haystack
        .windows(needle.len())
        .position(|window| window == needle)
    else {
        return false;
    };
    haystack[position..position + needle.len()].copy_from_slice(replacement);
    true
}

/// Reads from `stream` until `buffer` holds the HTTP header, which it returns.
fn read_http_header(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut chunk = [0_u8; 8192];
    loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            return Some(buffer.drain(..position + 4).collect());
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Calls `frame` for every complete frame read from `stream` after the HTTP header.
fn for_each_frame(
    mut stream: TcpStream,
    mut buffer: Vec<u8>,
    mut frame: impl FnMut(Vec<u8>, usize) -> bool,
) {
    let mut chunk = [0_u8; 8192];
    loop {
        while let Some((header, total)) = complete_frame(&buffer) {
            let bytes: Vec<u8> = buffer.drain(..total).collect();
            if !frame(bytes, header) {
                return;
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

impl Relay {
    /// Starts the relay on an ephemeral loopback port. A `legacy` relay hides the
    /// owned-subscriptions capability from the daemon and the feature from the bridge, so both
    /// sides speak the legacy protocol.
    pub(super) fn start(daemon: String, legacy: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
        let address = listener.local_addr().expect("relay address").to_string();
        let script = Arc::new((Mutex::new(Script::default()), Condvar::new()));
        let connections: Arc<Mutex<Vec<Arc<Connection>>>> = Arc::default();
        let legacy_patches = Arc::new(AtomicUsize::new(0));
        let relay = Self {
            address,
            script: script.clone(),
            connections: connections.clone(),
            legacy_patches: legacy_patches.clone(),
        };
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                if script.0.lock().expect("relay script").offline {
                    continue;
                }
                let Ok(upstream) = TcpStream::connect(&daemon) else {
                    continue;
                };
                let (Ok(client_reader), Ok(upstream_writer)) =
                    (client.try_clone(), upstream.try_clone())
                else {
                    continue;
                };
                let connection = Arc::new(Connection {
                    client: Mutex::new(client),
                    events: AtomicBool::new(false),
                });
                connections
                    .lock()
                    .expect("connections")
                    .push(connection.clone());
                let patches = legacy_patches.clone();
                let reader_connection = connection.clone();
                let reader_script = script.clone();
                std::thread::spawn(move || {
                    relay_client_to_daemon(
                        client_reader,
                        upstream_writer,
                        &reader_connection,
                        legacy,
                        &patches,
                        &reader_script,
                    );
                });
                let script = script.clone();
                let patches = legacy_patches.clone();
                std::thread::spawn(move || {
                    relay_daemon_to_client(upstream, &connection, legacy, &script, &patches);
                });
            }
        });
        relay
    }

    pub(super) fn set_offline(&self, offline: bool) {
        self.edit(|script| script.offline = offline);
        if offline {
            self.sever();
        }
    }

    /// Isolate the project list from the duplicate empty projects on workspace bootstrap.
    pub(super) fn observe_project_lists(&self) -> std::sync::mpsc::Receiver<Value> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.edit(|script| script.project_lists = Some(tx));
        rx
    }

    pub(super) fn set_history(&self, epoch: &str, entries: Value) {
        self.edit(|script| script.timeline = Some((epoch.to_owned(), entries)));
    }

    fn edit(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.0.lock().expect("relay script"));
    }

    /// Waits until a timeline response is held.
    fn wait_held(&self) {
        self.wait_held_count(1, "the bridge's timeline read");
    }

    /// Waits until `count` frames are held.
    fn wait_held_count(&self, count: usize, waiting_for: &str) {
        let (script, held) = &*self.script;
        let guard = script.lock().expect("relay script");
        let (guard, result) = held
            .wait_timeout_while(guard, TEST_TIMEOUT, |script| script.held.len() < count)
            .expect("relay script");
        assert!(
            !result.timed_out() && guard.held.len() >= count,
            "timed out waiting for {waiting_for}"
        );
    }

    /// Forwards the held frames containing `needle` to the bridge and keeps holding the others.
    fn release_held_containing(&self, needle: &str) {
        let held = {
            let mut script = self.script.0.lock().expect("relay script");
            let (release, keep) = std::mem::take(&mut script.held)
                .into_iter()
                .partition::<Vec<_>, _>(|(_, frame)| {
                    frame
                        .windows(needle.len())
                        .any(|window| window == needle.as_bytes())
                });
            script.held = keep;
            release
        };
        assert!(!held.is_empty(), "a held frame contains {needle}");
        for (connection, frame) in held {
            assert!(connection.write(&frame), "forward the held frame");
        }
    }

    /// Closes every bridge connection, so the bridge reconnects.
    fn sever(&self) {
        let mut connections = self.connections.lock().expect("connections");
        for connection in connections.drain(..) {
            let _ = connection
                .client
                .lock()
                .expect("connection writer")
                .shutdown(std::net::Shutdown::Both);
        }
    }

    /// Forwards the held frames to the bridge.
    fn release_held(&self) {
        let held = std::mem::take(&mut self.script.0.lock().expect("relay script").held);
        for (connection, frame) in held {
            assert!(connection.write(&frame), "forward the held frame");
        }
    }

    /// Sends a session message to the bridge's events connection.
    pub(super) fn inject_event(&self, message: Value) {
        let frame = text_frame(&json!({ "type": "session", "message": message }).to_string());
        let connections = self.connections.lock().expect("connections");
        let events: Vec<_> = connections
            .iter()
            .filter(|connection| connection.events.load(Ordering::SeqCst))
            .collect();
        assert_eq!(events.len(), 1, "one events connection");
        assert!(events[0].write(&frame), "inject the frame");
    }
}

fn relay_client_to_daemon(
    mut client: TcpStream,
    mut daemon: TcpStream,
    connection: &Connection,
    legacy: bool,
    legacy_patches: &AtomicUsize,
    script: &(Mutex<Script>, Condvar),
) {
    let mut buffer = Vec::new();
    let Some(header) = read_http_header(&mut client, &mut buffer) else {
        return;
    };
    if daemon.write_all(&header).is_err() {
        return;
    }
    for_each_frame(client, buffer, |mut frame, header| {
        if is_text(&frame) && frame[1] & 0x80 != 0 {
            let key = [
                frame[header - 4],
                frame[header - 3],
                frame[header - 2],
                frame[header - 1],
            ];
            let mut text: Vec<u8> = frame[header..]
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ key[index % 4])
                .collect();
            if text
                .windows(b"fetch_workspaces_request".len())
                .any(|window| window == b"fetch_workspaces_request")
            {
                connection.events.store(true, Ordering::SeqCst);
            }
            record_directory_or_timeline_request(&text, script);
            if legacy && replace_bytes(&mut text, OWNED_CAPABILITY, OWNED_CAPABILITY_HIDDEN) {
                legacy_patches.fetch_add(1, Ordering::SeqCst);
                for (index, byte) in text.iter().enumerate() {
                    frame[header + index] = byte ^ key[index % 4];
                }
            }
        }
        daemon.write_all(&frame).is_ok()
    });
    let _ = daemon.shutdown(std::net::Shutdown::Both);
}

/// Remembers the direction, cursor and limit of a `fetch_agent_timeline_request`.
fn record_directory_or_timeline_request(text: &[u8], script: &(Mutex<Script>, Condvar)) {
    let Ok(value) = serde_json::from_slice::<Value>(text) else {
        return;
    };
    let message = &value["message"];
    if message["type"] == "project.list.request"
        && let Some(tx) = &script.0.lock().expect("relay script").project_lists
    {
        let _ = tx.send(message.clone());
    }
    if message["type"] != "fetch_agent_timeline_request" {
        return;
    }
    let Some(request_id) = message["requestId"].as_str() else {
        return;
    };
    let direction = message["direction"].as_str().unwrap_or("tail").to_owned();
    let cursor = message["cursor"]["epoch"]
        .as_str()
        .zip(message["cursor"]["seq"].as_u64())
        .map(|(epoch, seq)| (epoch.to_owned(), seq));
    let limit = message["limit"].as_u64().unwrap_or(200);
    script
        .0
        .lock()
        .expect("relay script")
        .timeline_requests
        .insert(request_id.to_owned(), (direction, cursor, limit));
}

fn relay_daemon_to_client(
    mut daemon: TcpStream,
    connection: &Arc<Connection>,
    legacy: bool,
    script: &(Mutex<Script>, Condvar),
    legacy_patches: &AtomicUsize,
) {
    let mut buffer = Vec::new();
    let Some(header) = read_http_header(&mut daemon, &mut buffer) else {
        return;
    };
    if !connection.write(&header) {
        return;
    }
    for_each_frame(daemon, buffer, |frame, header| {
        if !is_text(&frame) {
            return connection.write(&frame);
        }
        let Ok(text) = std::str::from_utf8(&frame[header..]) else {
            return connection.write(&frame);
        };
        let mut text = text.to_owned();
        if legacy && text.contains(OWNED_FEATURE) {
            text = text.replace(OWNED_FEATURE, OWNED_FEATURE_HIDDEN);
            legacy_patches.fetch_add(1, Ordering::SeqCst);
        }
        let (lock, held) = script;
        let mut script = lock.lock().expect("relay script");
        if let Some(tx) = &script.project_lists {
            if text.contains("\"project.list.response\"") {
                let value: Value = serde_json::from_str(&text).unwrap();
                let _ = tx.send(value["message"].clone());
            } else if text.contains("\"fetch_workspaces_response\"") {
                let mut value: Value = serde_json::from_str(&text).unwrap();
                value["message"]["payload"]["emptyProjects"] = json!([]);
                text = value.to_string();
            }
        }
        if script
            .drop_containing
            .as_deref()
            .is_some_and(|needle| text.contains(needle))
        {
            return true;
        }
        if text.contains("\"fetch_agent_timeline_response\"")
            && let Some(host) = script.host.clone()
        {
            let mut value: Value = serde_json::from_str(&text).expect("timeline response JSON");
            let payload = &mut value["message"]["payload"];
            let request = payload["requestId"]
                .as_str()
                .and_then(|id| script.timeline_requests.get(id).cloned());
            let (direction, cursor, limit) = request.expect("a recorded timeline request");
            let page = host.page(
                &direction,
                cursor.as_ref(),
                limit,
                &script.host_rows,
                &script.retirements,
            );
            if let Some(start) = script.active_segment_start_seq {
                payload["activeSegmentStartSeq"] = json!(start);
            }
            if let (Some(payload), Value::Object(page)) = (payload.as_object_mut(), page) {
                payload.extend(page);
            }
            script
                .answered
                .push((direction, cursor.map(|(_, seq)| seq)));
            text = value.to_string();
        }
        if script
            .hold_containing
            .iter()
            .any(|needle| text.contains(needle.as_str()))
        {
            script.held.push((connection.clone(), text_frame(&text)));
            held.notify_all();
            return true;
        }
        if text.contains("\"fetch_agent_timeline_response\"")
            && let Some((epoch, entries)) = script.timeline.clone()
        {
            let mut value: Value = serde_json::from_str(&text).expect("timeline response JSON");
            value["message"]["payload"]["epoch"] = json!(epoch);
            value["message"]["payload"]["entries"] = entries;
            text = value.to_string();
            if script.hold_next_timeline {
                script.hold_next_timeline = false;
                script.held.push((connection.clone(), text_frame(&text)));
                held.notify_all();
                return true;
            }
        }
        drop(script);
        connection.write(&text_frame(&text))
    });
    let _ = connection
        .client
        .lock()
        .expect("connection writer")
        .shutdown(std::net::Shutdown::Both);
}

// ---------------------------------------------------------------------------
// Daemon, bridge and agent
// ---------------------------------------------------------------------------

/// The daemon's provider is the fake Claude, so nothing can start the real CLI.
fn write_fake_claude_config(home: &TempDir, fake_claude: &Path) {
    let config = json!({
        "agents": { "providers": { "claude": { "command": [fake_claude.to_string_lossy()] } } },
        "daemon": { "listen": "0" }
    });
    std::fs::write(home.path().join("config.json"), config.to_string())
        .expect("write fake Claude daemon config");
}

fn spawn_bridge(home: &Path, request_timeout: Duration) -> BridgeHandle {
    bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            home: home.to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: request_timeout,
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            usage_reports: true,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start")
}

pub(super) struct Harness {
    pub(super) daemon: DaemonHandle,
    pub(super) relay: Relay,
    pub(super) bridge: BridgeHandle,
    pub(super) _daemon_home: TempDir,
    _bridge_home: TempDir,
    workspace_dir: TempDir,
}

impl Harness {
    pub(super) async fn start(fake_claude: &Path, legacy: bool, request_timeout: Duration) -> Self {
        let daemon_home = tempfile::tempdir().expect("temporary daemon home");
        let bridge_home = tempfile::tempdir().expect("temporary bridge home");
        let workspace_dir = tempfile::tempdir().expect("temporary workspace directory");
        write_fake_claude_config(&daemon_home, fake_claude);
        let daemon = bounded(start_daemon(DaemonConfig {
            paseo_home: daemon_home.path().to_path_buf(),
            listen: "0".to_owned(),
        }))
        .await
        .expect("test daemon should start");
        let relay = Relay::start(daemon.local_addr().to_string(), legacy);
        paseo_core::acquire_pid_lock(
            bridge_home.path(),
            Some(relay.address.as_str()),
            Some(u64::from(std::process::id())),
        )
        .expect("publish the relay as the bridge home's daemon");
        let bridge = spawn_bridge(bridge_home.path(), request_timeout);
        let harness = Self {
            daemon,
            relay,
            bridge,
            _daemon_home: daemon_home,
            _bridge_home: bridge_home,
            workspace_dir,
        };
        harness.wait_for("the bootstrap directory", |event| {
            matches!(event, BridgeEvent::Directory { .. })
        });
        harness
    }

    /// Waits for a matching event; a disconnect fails the test.
    pub(super) fn wait_for(
        &self,
        waiting_for: &str,
        predicate: impl Fn(&BridgeEvent) -> bool,
    ) -> BridgeEvent {
        self.wait_for_within(TEST_TIMEOUT, waiting_for, predicate)
    }

    fn wait_for_within(
        &self,
        limit: Duration,
        waiting_for: &str,
        predicate: impl Fn(&BridgeEvent) -> bool,
    ) -> BridgeEvent {
        let deadline = Instant::now() + limit;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out after {limit:?} waiting for {waiting_for}"
            );
            match self.bridge.events.recv_timeout(Duration::from_millis(50)) {
                Ok(event) if predicate(&event) => return event,
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                    panic!("the bridge must stay connected, but disconnected: {reason}")
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("bridge event channel disconnected before {waiting_for}")
                }
            }
        }
    }

    /// Waits until the bridge lost its connection and connected again.
    fn wait_reconnected(&self) {
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut disconnected = false;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the bridge to reconnect"
            );
            match self.bridge.events.recv_timeout(Duration::from_millis(50)) {
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { .. })) => {
                    disconnected = true;
                }
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. }))
                    if disconnected =>
                {
                    return;
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("bridge event channel disconnected before the reconnect")
                }
            }
        }
    }

    fn command(&self, command: BridgeCommand) {
        self.bridge.commands.send(command).expect("bridge command");
    }

    /// Creates a workspace and an agent through a direct daemon connection and waits until the
    /// bridge lists the agent.
    pub(super) async fn create_agent(&self) -> String {
        let mut client = bounded(DaemonClient::connect(
            &self.daemon.local_addr().to_string(),
            self._daemon_home.path(),
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "timeline-epochs-test",
                "0",
                "timeline-epochs-test-client-id",
            ),
        ))
        .await
        .expect("test client should connect");
        let request_id = new_request_id();
        let response = bounded(client.request(
            SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
                workspace_id: None,
                agent: None,
                subscribe: None,
                request_id: request_id.clone(),
                idempotency_key: None,
                title: None,
                metadata: None,
                first_agent_context: None,
                internal: None,
                background: None,
                caller_agent_id: None,
                source: WorkspaceCreateSource::Directory {
                    path: self.workspace_dir.path().to_string_lossy().into_owned(),
                    project_id: None,
                },
            })),
            &request_id,
        ))
        .await
        .expect("workspace create should be answered");
        let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
            panic!("unexpected workspace create response: {response:?}");
        };
        let workspace_id = payload
            .workspace
            .as_option()
            .map(|workspace| workspace.id.clone())
            .expect("created workspace descriptor");
        let request_id = new_request_id();
        let response = bounded(client.request(
            SessionInboundMessage::AgentCreate(Box::new(AgentCreateRequest {
                idempotency_key: None,
                fields: AgentCreateFields {
                    config: AgentSessionConfig {
                        provider: "claude".to_owned(),
                        cwd: self.workspace_dir.path().to_string_lossy().into_owned(),
                        mode_id: None,
                        model: None,
                        thinking_option_id: None,
                        feature_values: None,
                        title: OptionalNullable::Missing,
                        provider_options: None,
                        tool_policy: None,
                        system_prompt: None,
                        mcp_servers: None,
                    },
                    env: None,
                    caller_agent_id: None,
                    initial_prompt: None,
                    client_message_id: None,
                    output_schema: None,
                    images: None,
                    auto_archive: None,
                    internal: None,
                    background: None,
                    detached: false,
                    labels: BTreeMap::new(),
                    metadata: None,
                },
                workspace_id: Some(workspace_id),
                worktree_name: None,
                git: None,
                worktree: None,
                attachments: None,
                agent_id: None,
                subscribe: None,
                request_id: request_id.clone(),
            })),
            &request_id,
        ))
        .await
        .expect("agent create should be answered");
        let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
            panic!("unexpected agent create response: {response:?}");
        };
        let agent_id = payload
            .agent
            .as_option()
            .map(|agent| agent.id.clone())
            .unwrap_or_else(|| panic!("agent create failed: {:?}", payload.error));
        client.close().await;
        self.wait_for("the agent in the directory", |event| match event {
            BridgeEvent::Directory { workspaces } => workspaces
                .iter()
                .flat_map(|workspace| workspace.agents.iter())
                .any(|agent| agent.id == agent_id),
            _ => false,
        });
        agent_id
    }

    pub(super) async fn shutdown(self) {
        assert!(
            self.bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
            "bridge should shut down within its bounded timeout"
        );
        bounded(self.daemon.shutdown())
            .await
            .expect("test daemon should shut down");
    }
}

/// One projected timeline row as a host sends it.
pub(super) fn timeline_row(seq: u64, text: &str) -> Value {
    json!({
        "provider": "claude",
        "item": { "type": "assistant_message", "text": text },
        "timestamp": "2026-01-01T00:00:00.000Z",
        "seqStart": seq,
        "seqEnd": seq,
        "sourceSeqRanges": [],
        "collapsed": []
    })
}

fn history_ids<'a>(event: &'a BridgeEvent, agent_id: &str) -> Option<Vec<&'a str>> {
    match event {
        BridgeEvent::AgentTimelineHistory {
            agent_id: actual,
            entries,
            ..
        } if actual == agent_id => Some(entries.iter().map(|entry| entry.id.as_str()).collect()),
        _ => None,
    }
}

fn is_reset(event: &BridgeEvent, agent_id: &str) -> bool {
    matches!(event, BridgeEvent::AgentTimelineReset { agent_id: actual, .. } if actual == agent_id)
}

fn require_fake_claude(test: &str) -> Option<PathBuf> {
    let path = fake_claude::find().ok();
    if path.is_none() {
        eprintln!(
            "skipping {test}: paseo-agent-fake-claude is not present next to the test target directory"
        );
    }
    path
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The host rewound the agent while it was unselected: reopening it reads an empty page in a new
/// epoch, and the rows shown for the old epoch are dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_an_agent_in_a_new_epoch_replaces_the_shown_rows() {
    let Some(fake_claude) =
        require_fake_claude("reopening_an_agent_in_a_new_epoch_replaces_the_shown_rows")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;

    harness.relay.edit(|script| {
        script.timeline = Some((
            "epoch-a".to_owned(),
            json!([timeline_row(1, "row from epoch A")]),
        ));
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the epoch A history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_ids(&shown, &agent_id),
        Some(vec![format!("{agent_id}-epoch-a-1").as_str()])
    );

    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.timeline = Some(("epoch-b".to_owned(), json!([])));
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.wait_for("the epoch A rows to be dropped", |event| {
        assert!(
            history_ids(event, &agent_id).is_none(),
            "no history row is shown for the empty epoch B page: {event:?}"
        );
        is_reset(event, &agent_id)
    });

    harness.shutdown().await;
}

/// A history read in flight when the host replaces the agent's timeline is dropped; the refetch
/// after the replacement is the first history shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_reply_superseded_by_a_replacement_is_not_shown() {
    let Some(fake_claude) =
        require_fake_claude("a_history_reply_superseded_by_a_replacement_is_not_shown")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;

    harness.relay.edit(|script| {
        script.timeline = Some((
            "epoch-a".to_owned(),
            json!([timeline_row(1, "row from epoch A")]),
        ));
        script.hold_next_timeline = true;
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.relay.wait_held();

    harness.relay.edit(|script| {
        script.timeline = Some((
            "epoch-b".to_owned(),
            json!([timeline_row(1, "row from epoch B")]),
        ));
    });
    harness.relay.inject_event(json!({
        "type": "agent.timeline.replacement",
        "payload": { "agentId": agent_id, "epoch": "epoch-b" }
    }));
    harness.wait_for("the replacement reset", |event| is_reset(event, &agent_id));

    harness.relay.release_held();
    let shown = harness.wait_for("the history after the replacement", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_ids(&shown, &agent_id),
        Some(vec![format!("{agent_id}-epoch-b-1").as_str()]),
        "the stale epoch A reply must not be shown after the replacement"
    );

    harness.shutdown().await;
}

/// A live row of the new epoch can reach the events connection after the host took the history
/// read of that epoch but before the bridge applies it. The read does not contain the row and the
/// subscription does not replay it, so the reset that retires the old epoch keeps it, and the
/// bridge still recognises a later copy of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_rows_of_the_new_epoch_survive_the_catch_up_reset() {
    let Some(fake_claude) =
        require_fake_claude("live_rows_of_the_new_epoch_survive_the_catch_up_reset")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;

    harness.relay.edit(|script| {
        script.timeline = Some((
            "epoch-a".to_owned(),
            json!([timeline_row(1, "row from epoch A")]),
        ));
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.wait_for("the epoch A history", |event| {
        history_ids(event, &agent_id).is_some()
    });

    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.timeline = Some((
            "epoch-b".to_owned(),
            json!([timeline_row(1, "row from epoch B")]),
        ));
        script.hold_next_timeline = true;
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.relay.wait_held();

    let live_row = |seq: u64| {
        json!({
            "type": "agent_stream",
            "payload": {
                "agentId": agent_id,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "epoch": "epoch-b",
                "seq": seq,
                "event": {
                    "type": "timeline",
                    "provider": "claude",
                    "item": { "type": "assistant_message", "text": format!("live row {seq}") }
                }
            }
        })
    };
    let live_id = |event: &BridgeEvent| match event {
        BridgeEvent::AgentTimeline {
            agent_id: actual,
            entry,
        } if *actual == agent_id => Some(entry.id.clone()),
        _ => None,
    };
    harness.relay.inject_event(live_row(2));
    let shown = harness.wait_for("the epoch B live row", |event| live_id(event).is_some());
    assert_eq!(live_id(&shown), Some(format!("{agent_id}-epoch-b-2")));

    harness.relay.release_held();
    let reset = harness.wait_for("the epoch A rows to be dropped", |event| {
        is_reset(event, &agent_id)
    });
    let BridgeEvent::AgentTimelineReset { keep_epoch, .. } = reset else {
        unreachable!("the predicate matched a reset");
    };
    assert_eq!(
        keep_epoch.as_deref(),
        Some("epoch-b"),
        "the reset keeps the live rows of the epoch being read"
    );
    let history = harness.wait_for("the epoch B history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_ids(&history, &agent_id),
        Some(vec![format!("{agent_id}-epoch-b-1").as_str()])
    );

    // The kept row's position is still remembered: a replayed copy is not shown again.
    harness.relay.inject_event(live_row(2));
    harness.relay.inject_event(live_row(3));
    let next = harness.wait_for("the next epoch B live row", |event| {
        live_id(event).is_some()
    });
    assert_eq!(live_id(&next), Some(format!("{agent_id}-epoch-b-3")));

    harness.shutdown().await;
}

fn history_seqs(event: &BridgeEvent, agent_id: &str) -> Option<Vec<u64>> {
    match event {
        BridgeEvent::AgentTimelineHistory {
            agent_id: actual,
            entries,
            ..
        } if actual == agent_id => Some(
            entries
                .iter()
                .map(|entry| entry.position.as_ref().expect("a daemon row").seq)
                .collect(),
        ),
        _ => None,
    }
}

/// The newest page and the ones before it hold a fixed number of rows, wherever turns begin.
/// Reading backwards must not move the head used for the next subscription, or that subscription will report "behind".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_pages_preserve_the_head_and_current_skips_catch_up() {
    use paseo_core::database::open_paseo_database;
    use paseo_core::timeline::{
        TIMELINE_SCHEMA, TimelineEntry as StoredEntry, TimelineScope, TimelineSeed,
        create_sqlite_timeline_backend,
    };

    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    // Seed the open agent's disposable database. Leave both directions of the relay untouched.
    let entries = (1..=85)
        .flat_map(|turn| {
            ["user_message", "reasoning", "assistant_message"].map(|kind| {
                StoredEntry::new(json!({"type": kind, "text": format!("{kind} {turn}")}))
            })
        })
        .collect();
    {
        let db = open_paseo_database(harness._daemon_home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&db)
            .create(
                &TimelineScope::root(&agent_id),
                &TimelineSeed {
                    epoch: Some("history".to_owned()),
                    entries,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let select = || {
        harness.command(BridgeCommand::SelectAgent {
            agent_id: agent_id.clone(),
        })
    };
    let read_page = |request, first, last| {
        let history = harness.wait_for("a history page", |event| {
            history_ids(event, &agent_id).is_some()
        });
        assert_eq!(
            history_seqs(&history, &agent_id).unwrap(),
            (first..=last).collect::<Vec<_>>()
        );
        let BridgeEvent::AgentTimelineHistory {
            older_request,
            start_cursor: Some(cursor),
            has_older,
            entries,
            ..
        } = history
        else {
            panic!("page missing its start cursor")
        };
        assert_eq!(older_request, request);
        assert_eq!(cursor.epoch, "history");
        assert_eq!(cursor.seq, first);
        assert_eq!(has_older, first > 1);
        (cursor, entries)
    };

    select();
    let (cursor, mut rows) = read_page(None, 216, 255);
    harness.command(BridgeCommand::FetchOlderTimeline {
        agent_id: agent_id.clone(),
        cursor,
        request_id: 7,
    });
    let (cursor, older) = read_page(Some(7), 176, 215);
    timeline::merge_history(&mut rows, older);

    harness.command(BridgeCommand::DeselectAgent);
    select();
    harness.wait_for("the daemon to confirm seq 255 is current", |event| {
        assert!(
            history_ids(event, &agent_id).is_none(),
            "unexpected catch-up"
        );
        matches!(event, BridgeEvent::AgentTimelineCurrent { agent_id: id } if id == &agent_id)
    });

    // Wait for another read on the timeline connection before counting requests.
    harness.command(BridgeCommand::FetchOlderTimeline {
        agent_id: agent_id.clone(),
        cursor,
        request_id: 8,
    });
    let (_, earlier) = read_page(Some(8), 136, 175);
    timeline::merge_history(&mut rows, earlier);
    assert_eq!(rows.len(), 120);
    assert_eq!(rows[0].body, "user_message 46");
    assert_eq!(rows[119].body, "assistant_message 85");
    harness.relay.edit(|script| {
        let mut reads: Vec<_> = script.timeline_requests.values().cloned().collect();
        reads.sort();
        assert_eq!(
            reads,
            [
                ("before".to_owned(), Some(("history".to_owned(), 176)), 40),
                ("before".to_owned(), Some(("history".to_owned(), 216)), 40),
                ("tail".to_owned(), None, 40),
            ]
        );
    });
    harness.shutdown().await;
}

/// Shows the newest page of `1..=50` of the host timeline for a new agent, deselects it and lets the host timeline
/// become `host` meanwhile, then reselects it. Returns the agent id and the timeline events of the
/// reselection: any reset, then the history.
async fn reselect_after_host_grew(
    harness: &Harness,
    host: HostTimeline,
) -> (String, Vec<BridgeEvent>) {
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 50,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((11..=50).collect::<Vec<_>>())
    );

    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.host = Some(host);
        script.answered.clear();
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let mut events = Vec::new();
    let resets = std::cell::RefCell::new(Vec::new());
    let history = harness.wait_for("the catch-up history", |event| {
        if is_reset(event, &agent_id) {
            resets.borrow_mut().push(event.clone());
        }
        history_ids(event, &agent_id).is_some()
    });
    events.extend(resets.into_inner());
    events.push(history);
    (agent_id, events)
}

/// The rows shown before the app was closed are drawn at once, and only what the host appended
/// since is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saved_rows_are_shown_after_a_restart_while_the_newer_ones_are_read() {
    use paseo_desktop::timeline_cache::{self, SavedTimeline};

    let fake = fake_claude::find().expect("fake Claude");
    let mut harness = Harness::start(&fake, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    let host = |last| {
        Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last,
        })
    };
    harness.relay.edit(|script| script.host = host(50));
    let select = BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    };
    harness.command(select.clone());
    let shown = harness.wait_for("the first history", |event| {
        assert!(!matches!(event, BridgeEvent::AgentTimelineSaved(_)));
        history_ids(event, &agent_id).is_some()
    });
    let BridgeEvent::AgentTimelineHistory {
        entries,
        start_cursor: Some(start),
        ..
    } = shown
    else {
        panic!("the first page has a start cursor")
    };
    let saved = SavedTimeline::new(&agent_id, &entries, &start, true);
    let server_id = std::fs::read_to_string(harness._daemon_home.path().join("server-id"))
        .expect("server id")
        .trim()
        .to_owned();
    let folder = timeline_cache::directory(harness._bridge_home.path(), &server_id);
    harness.command(BridgeCommand::SaveTimeline {
        server_id,
        timeline: Box::new(saved.clone()),
    });
    let deadline = Instant::now() + TEST_TIMEOUT;
    while std::fs::read_dir(&folder).map_or(0, Iterator::count) != 1 {
        assert!(Instant::now() < deadline, "the timeline was not saved");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(harness.bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT));
    harness.relay.edit(|script| {
        script.host = host(53);
        script.answered.clear();
    });
    harness.bridge = spawn_bridge(harness._bridge_home.path(), Duration::from_secs(2));
    let lists_agent = |workspaces: &[paseo_desktop::state::Workspace]| {
        let mut agents = workspaces.iter().flat_map(|own| &own.agents);
        agents.any(|agent| agent.id == agent_id)
    };
    let first = harness.bridge.events.recv_timeout(TEST_TIMEOUT).unwrap();
    let BridgeEvent::SavedDirectory {
        timelines,
        workspaces,
        projects,
        ..
    } = first
    else {
        panic!("the saved lists come before the connection, not {first:?}")
    };
    assert_eq!(timelines, folder);
    assert!(lists_agent(&workspaces));
    assert_eq!(projects.len(), 1);
    harness.wait_for(
        "the agent in the directory",
        |event| matches!(event, BridgeEvent::Directory { workspaces } if lists_agent(workspaces)),
    );
    harness.command(select);
    let drawn = harness.wait_for("the saved rows", |event| {
        assert!(history_ids(event, &agent_id).is_none());
        matches!(event, BridgeEvent::AgentTimelineSaved(_))
    });
    assert_eq!(drawn, BridgeEvent::AgentTimelineSaved(Box::new(saved)));
    let newer = harness.wait_for("the newer rows", |event| {
        assert!(!is_reset(event, &agent_id));
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(history_seqs(&newer, &agent_id), Some(vec![51, 52, 53]));
    harness.relay.edit(|script| {
        assert_eq!(script.answered, [("after".to_owned(), Some(50))]);
    });

    harness.shutdown().await;
}

/// Rows the host appended while the agent was unselected are read forward from the end of the
/// shown rows, so the shown timeline stays contiguous even when more than one page was appended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reselecting_an_agent_reads_the_rows_appended_meanwhile_forward() {
    let Some(fake_claude) =
        require_fake_claude("reselecting_an_agent_reads_the_rows_appended_meanwhile_forward")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;

    let (agent_id, events) = reselect_after_host_grew(
        &harness,
        HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 450,
        },
    )
    .await;

    assert_eq!(events.len(), 1, "no shown row is dropped: {events:?}");
    assert_eq!(
        history_seqs(&events[0], &agent_id),
        Some((51..=450).collect::<Vec<_>>()),
        "the rows after the shown 1..=50 are read, not only the newest page"
    );
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![
            ("after".to_owned(), Some(50)),
            ("after".to_owned(), Some(250))
        ]
    );

    harness.shutdown().await;
}

/// Upstream answers a forward page with every projected row one of whose source seqs falls in it,
/// at the row's original anchor: a tool call started on one catch-up page and completed on the
/// next is on both pages. It is shown once, at its anchor, with the completed projection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_row_on_two_catch_up_pages_is_shown_once_at_its_anchor() {
    let Some(fake_claude) =
        require_fake_claude("a_tool_row_on_two_catch_up_pages_is_shown_once_at_its_anchor")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    // The tool call starts at 150 (first page, 51..=250) and completes at 350 (second page).
    let mut running = timeline_row(150, "");
    running["item"] = tool_call_item("running");
    running["sourceSeqRanges"] = json!([{ "startSeq": 150, "endSeq": 150 }]);
    let mut completed = timeline_row(150, "");
    completed["item"] = tool_call_item("completed");
    completed["seqEnd"] = json!(350);
    completed["sourceSeqRanges"] = json!([
        { "startSeq": 150, "endSeq": 150 },
        { "startSeq": 350, "endSeq": 350 }
    ]);
    harness.relay.edit(|script| {
        script.host_rows = BTreeMap::from([(150, running), (350, completed)]);
    });

    let (agent_id, events) = reselect_after_host_grew(
        &harness,
        HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 450,
        },
    )
    .await;

    assert_eq!(events.len(), 1, "no shown row is dropped: {events:?}");
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![
            ("after".to_owned(), Some(50)),
            ("after".to_owned(), Some(250))
        ],
        "the tool row straddles the two catch-up pages"
    );
    assert_eq!(
        history_seqs(&events[0], &agent_id),
        Some((51..=450).filter(|&seq| seq != 350).collect::<Vec<_>>()),
        "the tool row is shown once, at its anchor, in seq order"
    );
    let BridgeEvent::AgentTimelineHistory { entries, .. } = &events[0] else {
        unreachable!("the catch-up history");
    };
    let tool_id = format!("{agent_id}-epoch-a-150");
    let tool: Vec<&TimelineEntry> = entries.iter().filter(|entry| entry.id == tool_id).collect();
    assert_eq!(tool.len(), 1, "the tool row is shown once: {tool:?}");
    assert_eq!(tool[0].body, "Tool call completed");

    harness.shutdown().await;
}

/// A tool call already shown running (anchored before the catch-up cursor) that completes on the
/// second catch-up page is on that page alone, ahead of its rows at its original anchor, as
/// upstream's `selectAfter` returns it. The catch-up shows it at its anchor, in seq order, not
/// after the first page's newer rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_row_first_on_a_later_catch_up_page_is_shown_at_its_anchor() {
    let Some(fake_claude) =
        require_fake_claude("a_tool_row_first_on_a_later_catch_up_page_is_shown_at_its_anchor")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    // The tool call starts at 30 (shown, 1..=50) and completes at 350 (second page, 251..=450).
    let mut running = timeline_row(30, "");
    running["item"] = tool_call_item("running");
    running["sourceSeqRanges"] = json!([{ "startSeq": 30, "endSeq": 30 }]);
    let mut completed = timeline_row(30, "");
    completed["item"] = tool_call_item("completed");
    completed["seqEnd"] = json!(350);
    completed["sourceSeqRanges"] = json!([
        { "startSeq": 30, "endSeq": 30 },
        { "startSeq": 350, "endSeq": 350 }
    ]);
    harness.relay.edit(|script| {
        script.host_rows = BTreeMap::from([(30, running), (350, completed)]);
    });

    let (agent_id, events) = reselect_after_host_grew(
        &harness,
        HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 450,
        },
    )
    .await;

    assert_eq!(events.len(), 1, "no shown row is dropped: {events:?}");
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![
            ("after".to_owned(), Some(50)),
            ("after".to_owned(), Some(250))
        ],
        "the tool row first appears on the second catch-up page"
    );
    let expected: Vec<u64> = std::iter::once(30)
        .chain((51..=450).filter(|&seq| seq != 350))
        .collect();
    assert_eq!(
        history_seqs(&events[0], &agent_id),
        Some(expected),
        "the tool row is shown at its anchor, in seq order"
    );
    let BridgeEvent::AgentTimelineHistory { entries, .. } = &events[0] else {
        unreachable!("the catch-up history");
    };
    assert_eq!(entries[0].id, format!("{agent_id}-epoch-a-30"));
    assert_eq!(entries[0].body, "Tool call completed");

    harness.shutdown().await;
}

/// When more rows followed the shown ones than the desktop keeps, the catch-up gives up on them:
/// the shown rows are dropped and the newest contiguous tail is shown instead of a gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_catch_up_longer_than_the_kept_timeline_shows_the_newest_tail_instead() {
    let Some(fake_claude) = require_fake_claude(
        "a_catch_up_longer_than_the_kept_timeline_shows_the_newest_tail_instead",
    ) else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;

    let (agent_id, events) = reselect_after_host_grew(
        &harness,
        HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 2_000,
        },
    )
    .await;

    assert_eq!(events.len(), 2, "a reset, then the history: {events:?}");
    let BridgeEvent::AgentTimelineReset {
        keep_epoch,
        keep_after,
        ..
    } = &events[0]
    else {
        panic!("the shown rows are dropped first: {events:?}");
    };
    assert_eq!(keep_epoch.as_deref(), Some("epoch-a"));
    assert_eq!(*keep_after, Some(50), "the shown 1..=50 are dropped");
    assert_eq!(
        history_seqs(&events[1], &agent_id),
        Some((1_961..=2_000).collect::<Vec<_>>())
    );
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    let mut expected: Vec<(String, Option<u64>)> = (0..5)
        .map(|page| ("after".to_owned(), Some(50 + page * 200)))
        .collect();
    expected.push(("tail".to_owned(), None));
    assert_eq!(answered, expected);

    harness.shutdown().await;
}

/// A host that no longer holds the rows after the shown ones answers the forward read with a gap
/// and its newest tail; the shown rows are dropped so the tail is not joined to them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_catch_up_the_host_reports_as_a_gap_replaces_the_shown_rows() {
    let Some(fake_claude) =
        require_fake_claude("a_catch_up_the_host_reports_as_a_gap_replaces_the_shown_rows")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;

    let (agent_id, events) = reselect_after_host_grew(
        &harness,
        HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 300,
            last: 450,
        },
    )
    .await;

    assert_eq!(events.len(), 2, "a reset, then the history: {events:?}");
    assert!(
        matches!(
            &events[0],
            BridgeEvent::AgentTimelineReset { keep_epoch, keep_after: Some(50), .. }
                if keep_epoch.as_deref() == Some("epoch-a")
        ),
        "the shown 1..=50 are dropped: {events:?}"
    );
    assert_eq!(
        history_seqs(&events[1], &agent_id),
        Some((300..=450).collect::<Vec<_>>())
    );

    harness.shutdown().await;
}

/// An `agent_stream` timeline frame of `epoch-a` as the timeline subscription delivers it.
fn live_timeline_row(agent_id: &str, seq: u64, item: Value) -> Value {
    json!({
        "type": "agent_stream",
        "payload": {
            "agentId": agent_id,
            "timestamp": "2026-01-01T00:00:01.000Z",
            "epoch": "epoch-a",
            "seq": seq,
            "event": { "type": "timeline", "provider": "claude", "item": item }
        }
    })
}

fn assistant_item(text: &str) -> Value {
    json!({ "type": "assistant_message", "text": text })
}

fn tool_call_item(status: &str) -> Value {
    json!({
        "type": "tool_call",
        "callId": "call-1",
        "name": "bash",
        "status": status,
        "error": null,
        "detail": { "type": "shell", "command": "ls" }
    })
}

/// The live row of the agent in a bridge event.
fn live_entry<'a>(event: &'a BridgeEvent, agent_id: &str) -> Option<&'a TimelineEntry> {
    match event {
        BridgeEvent::AgentTimeline {
            agent_id: actual,
            entry,
        } if actual == agent_id => Some(entry),
        _ => None,
    }
}

/// Shows `1..=10` of the host timeline for a new agent, then lets the host timeline grow to
/// `1..=last` (with `rows` replacing generated ones) and drops the bridge's connections. The
/// bridge reconnects; the directory replies of the new connection are held. Returns the agent id.
async fn reconnect_with_held_directories(
    harness: &Harness,
    last: u64,
    rows: BTreeMap<u64, Value>,
) -> String {
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 10,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((1..=10).collect::<Vec<_>>())
    );

    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last,
        });
        script.host_rows = rows;
        script.answered.clear();
        script.hold_containing = vec![
            "\"fetch_workspaces_response\"".to_owned(),
            "\"fetch_agents_response\"".to_owned(),
        ];
    });
    harness.relay.sever();
    harness.wait_reconnected();
    harness
        .relay
        .wait_held_count(2, "the directory replies of the new connection");
    agent_id
}

/// Rows the host wrote while the bridge was disconnected are read from where the shown rows
/// ended, even when the timeline subscription delivers a newer row before the directories of the
/// new connection arrive: the shown timeline stays contiguous.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_row_before_the_reconnect_bootstrap_does_not_skip_the_missed_rows() {
    let Some(fake_claude) = require_fake_claude(
        "a_live_row_before_the_reconnect_bootstrap_does_not_skip_the_missed_rows",
    ) else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    // The host wrote 11..=15 while disconnected; 16 reaches the bridge live.
    let agent_id = reconnect_with_held_directories(&harness, 16, BTreeMap::new()).await;
    harness.relay.inject_event(live_timeline_row(
        &agent_id,
        16,
        assistant_item("live row 16"),
    ));
    harness.relay.edit(|script| script.hold_containing.clear());
    harness.relay.release_held();

    let live_seqs = std::cell::RefCell::new(Vec::new());
    let history = harness.wait_for("the catch-up history", |event| {
        assert!(
            !is_reset(event, &agent_id),
            "no shown row is dropped: {event:?}"
        );
        if let Some(entry) = live_entry(event, &agent_id) {
            live_seqs
                .borrow_mut()
                .push(entry.position.as_ref().expect("a daemon row").seq);
        }
        history_ids(event, &agent_id).is_some()
    });
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![("after".to_owned(), Some(10))],
        "the catch-up resumes after the rows shown before the disconnect"
    );
    let caught_up = history_seqs(&history, &agent_id).expect("the catch-up history");
    assert_eq!(caught_up, (11..=16).collect::<Vec<_>>());
    let mut shown: Vec<u64> = (1..=10)
        .chain(caught_up)
        .chain(live_seqs.into_inner())
        .collect();
    shown.sort_unstable();
    shown.dedup();
    assert_eq!(
        shown,
        (1..=16).collect::<Vec<_>>(),
        "the shown rows are contiguous"
    );

    harness.shutdown().await;
}

/// A reply chunk that reaches the desktop live before the catch-up read folds into the reply
/// shown before the disconnect, across the rows the host wrote meanwhile. When the catch-up then
/// shows one of those rows (here a tool call) between them, the reply is split around it, so the
/// chunk stays after the tool call as it was written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_catch_up_row_inside_a_folded_live_reply_splits_it_in_order() {
    let Some(fake_claude) =
        require_fake_claude("a_catch_up_row_inside_a_folded_live_reply_splits_it_in_order")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 10,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("the first history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!("the predicate matched a history");
    };
    let mut rows: Vec<TimelineEntry> = Vec::new();
    timeline::merge_history(&mut rows, entries);
    let shown_before = rows.len();
    assert_eq!(
        rows.last().map(|row| row.kind),
        Some(TimelineKind::Assistant)
    );

    // The host wrote the tool call at 11 while the bridge was away; the catch-up snapshot ends
    // there, and the reply's next chunk at 12 reaches the bridge live first.
    let mut tool = timeline_row(11, "");
    tool["item"] = tool_call_item("completed");
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 11,
        });
        script.host_rows = BTreeMap::from([(11, tool)]);
        script.answered.clear();
        script.hold_containing = vec![
            "\"fetch_workspaces_response\"".to_owned(),
            "\"fetch_agents_response\"".to_owned(),
        ];
    });
    harness.relay.sever();
    harness.wait_reconnected();
    harness
        .relay
        .wait_held_count(2, "the directory replies of the new connection");
    // The directories arrive; the catch-up read's reply is held while the chunk streams.
    harness.relay.edit(|script| {
        script.hold_containing = vec!["\"fetch_agent_timeline_response\"".to_owned()];
    });
    harness.relay.release_held();
    harness.relay.wait_held();
    harness
        .relay
        .inject_event(live_timeline_row(&agent_id, 12, assistant_item(" tail")));
    let live = harness.wait_for("the live chunk", |event| {
        live_entry(event, &agent_id).is_some()
    });
    let live = live_entry(&live, &agent_id).expect("a live row").clone();
    timeline::apply_live_row(&mut rows, live);
    assert_eq!(rows.len(), shown_before, "the chunk folds into the reply");
    assert!(rows[shown_before - 1].body.ends_with("host row 10 tail"));

    harness.relay.edit(|script| script.hold_containing.clear());
    harness.relay.release_held();
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("the catch-up history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!("the predicate matched a history");
    };
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.position.as_ref().expect("a daemon row").seq)
            .collect::<Vec<_>>(),
        [11],
        "the catch-up ends inside the gap"
    );
    timeline::merge_history(&mut rows, entries);

    let tail: Vec<&str> = rows[shown_before - 1..]
        .iter()
        .map(|row| row.body.as_str())
        .collect();
    assert_eq!(tail.len(), 3, "{rows:?}");
    assert!(tail[0].ends_with("host row 10"), "{tail:?}");
    assert_eq!(&tail[1..], ["Tool call completed", " tail"]);
    assert_eq!(rows[shown_before + 1].id, format!("{agent_id}-epoch-a-12"));

    harness.shutdown().await;
}

/// A live row buffered during the reconnect bootstrap that the catch-up read already shows in
/// projected form is not shown over it: the completed tool call stays, not its running row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_buffered_live_row_covered_by_the_catch_up_does_not_replace_its_projected_row() {
    let Some(fake_claude) = require_fake_claude(
        "a_buffered_live_row_covered_by_the_catch_up_does_not_replace_its_projected_row",
    ) else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let mut completed = timeline_row(11, "");
    completed["item"] = tool_call_item("completed");
    completed["sourceSeqRanges"] = json!([{ "startSeq": 11, "endSeq": 11 }]);
    let agent_id =
        reconnect_with_held_directories(&harness, 11, BTreeMap::from([(11, completed)])).await;
    harness
        .relay
        .inject_event(live_timeline_row(&agent_id, 11, tool_call_item("running")));
    // The agent directory arrives first, so the running row stays buffered until the history.
    harness
        .relay
        .release_held_containing("\"fetch_agents_response\"");
    harness.relay.edit(|script| script.hold_containing.clear());
    harness.relay.release_held();

    let history = harness.wait_for("the catch-up history", |event| {
        assert!(
            live_entry(event, &agent_id).is_none(),
            "the buffered row is not shown before the history: {event:?}"
        );
        history_ids(event, &agent_id).is_some()
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = &history else {
        unreachable!("the predicate matched a history");
    };
    let tool_id = format!("{agent_id}-epoch-a-11");
    assert!(
        entries
            .iter()
            .any(|entry| entry.id == tool_id && entry.body == "Tool call completed"),
        "the history shows the completed tool call: {entries:?}"
    );

    // Anything flushed after the history precedes this row.
    harness.relay.inject_event(live_timeline_row(
        &agent_id,
        12,
        assistant_item("live row 12"),
    ));
    let next = harness.wait_for("the next live row", |event| {
        if let Some(entry) = live_entry(event, &agent_id) {
            assert_ne!(
                entry.id, tool_id,
                "the buffered running row must not replace the completed one: {entry:?}"
            );
        }
        live_entry(event, &agent_id).is_some()
    });
    assert_eq!(
        live_entry(&next, &agent_id).map(|entry| entry.id.as_str()),
        Some(format!("{agent_id}-epoch-a-12").as_str())
    );

    harness.shutdown().await;
}

/// A legacy host need not answer a permission response on the connection that sent it. The
/// prompt queued behind it still goes out at once instead of waiting out the request timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_permission_responses_do_not_block_later_commands() {
    let Some(fake_claude) =
        require_fake_claude("legacy_permission_responses_do_not_block_later_commands")
    else {
        return;
    };
    // Far longer than the bound below, so a control loop waiting for a reply fails the test.
    let request_timeout = Duration::from_secs(30);
    let harness = Harness::start(&fake_claude, true, request_timeout).await;
    assert!(
        harness.relay.legacy_patches.load(Ordering::SeqCst) >= 4,
        "both bridge connections speak the legacy protocol"
    );
    harness.relay.edit(|script| {
        script.drop_containing = Some("perm-never-answered".to_owned());
    });

    harness.command(BridgeCommand::RespondPermission {
        agent_id: "agent-without-session".to_owned(),
        permission_id: "perm-never-answered".to_owned(),
        response: paseo_protocol::AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        },
    });
    harness.command(BridgeCommand::SendPrompt {
        agent_id: "agent-without-session".to_owned(),
        text: "next prompt".to_owned(),
    });
    let failure = harness.wait_for_within(
        Duration::from_secs(5),
        "the daemon's answer to the prompt behind the permission response",
        |event| {
            matches!(
                event,
                BridgeEvent::Error { message, .. } if message.contains("agent-without-session")
            )
        },
    );
    let BridgeEvent::Error { title, message } = failure else {
        unreachable!("the predicate matched an error event");
    };
    assert_eq!(title, "エージェントの操作に失敗しました", "{message}");
    assert!(
        !message.contains("timed out"),
        "the prompt was answered, not timed out: {message}"
    );

    harness.shutdown().await;
}

fn lists_agent(event: &BridgeEvent, agent_id: &str) -> Option<bool> {
    match event {
        BridgeEvent::Directory { workspaces } => Some(
            workspaces
                .iter()
                .any(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id)),
        ),
        _ => None,
    }
}

/// An agent that leaves the directory (archived in upstream) loses its timeline in the UI. When
/// it is listed again (restored) and selected, its history is read afresh from the newest tail,
/// not only the rows after the cursor of rows the UI no longer holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_listed_again_after_leaving_the_directory_reads_its_history_afresh() {
    let Some(fake_claude) = require_fake_claude(
        "an_agent_listed_again_after_leaving_the_directory_reads_its_history_afresh",
    ) else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 50,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((11..=50).collect::<Vec<_>>())
    );
    harness.command(BridgeCommand::DeselectAgent);

    // Archived: the directory drops the agent, and the UI its timeline.
    harness.relay.inject_event(json!({
        "type": "agent_update",
        "payload": { "kind": "remove", "agentId": agent_id }
    }));
    harness.wait_for("the directory without the agent", |event| {
        lists_agent(event, &agent_id) == Some(false)
    });

    // Restored: the agent is listed again (here by the bootstrap after a reconnect).
    harness.relay.sever();
    harness.wait_reconnected();
    harness.wait_for("the directory with the agent again", |event| {
        lists_agent(event, &agent_id) == Some(true)
    });
    harness.relay.edit(|script| script.answered.clear());

    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the history after the restore", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((11..=50).collect::<Vec<_>>()),
        "the newest page is shown again"
    );
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(answered, vec![("tail".to_owned(), None)]);

    harness.shutdown().await;
}

/// Upstream still answers exact-id reads of an archived agent. Archiving the selected agent must
/// not make the bridge read it again and list it from that snapshot: the directory subscription
/// alone decides membership.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archiving_the_selected_agent_does_not_list_it_again() {
    let Some(fake_claude) =
        require_fake_claude("archiving_the_selected_agent_does_not_list_it_again")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 5,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });

    // Archived while selected. The in-process daemon still knows the agent, so an exact-id read
    // returns its snapshot, as upstream does for archived agents.
    harness.relay.inject_event(json!({
        "type": "agent_update",
        "payload": { "kind": "remove", "agentId": agent_id }
    }));
    harness.wait_for("the directory without the agent", |event| {
        lists_agent(event, &agent_id) == Some(false)
    });

    let deadline = Instant::now() + Duration::from_millis(1_500);
    while Instant::now() < deadline {
        match harness
            .bridge
            .events
            .recv_timeout(Duration::from_millis(50))
        {
            Ok(event) => {
                assert_ne!(
                    lists_agent(&event, &agent_id),
                    Some(true),
                    "the archived agent must not be listed again"
                );
                assert!(
                    history_ids(&event, &agent_id).is_none(),
                    "no history is shown for the archived agent: {event:?}"
                );
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("bridge event channel disconnected"),
        }
    }

    harness.shutdown().await;
}

fn set_host_end(harness: &Harness, last: u64) {
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last,
        });
    });
}

fn live_rewind(agent_id: &str, seq: u64, retire_from_seq: u64) -> Value {
    json!({
        "type": "agent.timeline.rewind",
        "payload": { "agentId": agent_id, "epoch": "epoch-a", "seq": seq, "retireFromSeq": retire_from_seq }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_rewind_retires_anchors_once_and_a_gap_reloads_the_tail() {
    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    set_host_end(&harness, 5);
    harness.relay.edit(|script| {
        let mut tool = timeline_row(2, "");
        tool["item"] = tool_call_item("completed");
        tool["seqEnd"] = json!(5);
        tool["sourceSeqRanges"] = json!([
            {"startSeq":2, "endSeq":2}, {"startSeq":5, "endSeq":5}
        ]);
        script.host_rows.insert(2, tool.clone());
        script.host_rows.insert(5, tool);
        let mut prompt = timeline_row(4, "");
        prompt["item"] = json!({
            "type":"user_message", "text":"rewind me", "messageId":"public", "clientMessageId":"local"
        });
        script.host_rows.insert(4, prompt);
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("initial history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!()
    };
    let mut rows = Vec::new();
    timeline::merge_history(&mut rows, entries);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].message_id.as_deref(), Some("public"));
    assert_eq!(rows[3].client_message_id.as_deref(), Some("local"));
    rows.push(TimelineEntry {
        id: "pending".into(),
        kind: TimelineKind::User,
        ..Default::default()
    });
    harness.relay.edit(|script| script.answered.clear());

    harness.relay.inject_event(live_rewind(&agent_id, 6, 4));
    let BridgeEvent::AgentTimelineRewind { epoch, seq, retire_from_seq, .. } = harness.wait_for("ordered rewind", |event| {
        matches!(event, BridgeEvent::AgentTimelineRewind { agent_id: id, .. } if *id == agent_id)
    }) else { unreachable!() };
    assert_eq!((epoch.as_str(), seq, retire_from_seq), ("epoch-a", 6, 4));
    timeline::apply_rewind(&mut rows, &epoch, seq, retire_from_seq);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1].position.as_ref().unwrap().seq_end, 5);
    assert_eq!(rows[2].body, "host row 3");
    assert_eq!(rows[3].id, "pending");

    // The next live row is a barrier for duplicate delivery on the same connection.
    harness.relay.inject_event(live_rewind(&agent_id, 6, 4));
    harness
        .relay
        .inject_event(live_timeline_row(&agent_id, 7, assistant_item("next")));
    harness.wait_for("row after duplicate", |event| {
        assert!(!matches!(event, BridgeEvent::AgentTimelineRewind { .. }));
        assert!(!is_reset(event, &agent_id));
        live_entry(event, &agent_id).is_some_and(|entry| entry.body == "next")
    });
    set_host_end(&harness, 10);
    harness.relay.edit(|script| {
        assert!(
            script.answered.is_empty(),
            "contiguous rewind needs no read"
        );
        script.host_rows.clear();
        script.retirements.push(AgentTimelineRetirement {
            seq: 9,
            retire_from_seq: 2,
        });
    });
    // No event for 8. The rewind cannot be applied to this incomplete timeline.
    harness.relay.inject_event(live_rewind(&agent_id, 9, 2));
    let history = harness.wait_for("tail after rewind gap", |event| {
        assert!(!matches!(event, BridgeEvent::AgentTimelineRewind { .. }));
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(history_seqs(&history, &agent_id), Some(vec![1, 10]));
    harness
        .relay
        .edit(|script| assert_eq!(script.answered, vec![("tail".to_owned(), None)]));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retirement_only_page_removes_rows_and_advances_the_cursor() {
    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    let select = || {
        harness.command(BridgeCommand::SelectAgent {
            agent_id: agent_id.clone(),
        });
        harness.wait_for("history", |event| {
            assert!(!is_reset(event, &agent_id));
            history_ids(event, &agent_id).is_some()
        })
    };
    set_host_end(&harness, 4);
    harness.relay.edit(|script| {
        for seq in 1..=4 {
            let mut row = timeline_row(seq, &format!("host row {seq}"));
            row["item"]["messageId"] = json!(format!("message-{seq}"));
            script.host_rows.insert(seq, row);
        }
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = select() else {
        unreachable!()
    };
    let mut rows = Vec::new();
    timeline::merge_history(&mut rows, entries);
    harness.command(BridgeCommand::DeselectAgent);
    set_host_end(&harness, 5);
    let cut = AgentTimelineRetirement {
        seq: 5,
        retire_from_seq: 3,
    };
    harness.relay.edit(|script| {
        script.answered.clear();
        script.retirements.push(cut);
        script.active_segment_start_seq = Some(1);
    });
    let BridgeEvent::AgentTimelineHistory {
        entries,
        retirements,
        active_segment_start_seq,
        ..
    } = select()
    else {
        unreachable!()
    };
    assert_eq!(active_segment_start_seq, Some(1));
    assert_eq!(retirements, [cut]);
    assert!(entries.is_empty());
    for cut in retirements {
        timeline::apply_rewind(&mut rows, "epoch-a", cut.seq, cut.retire_from_seq);
    }
    timeline::merge_history(&mut rows, entries);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].body, "host row 2");

    harness.command(BridgeCommand::DeselectAgent);
    set_host_end(&harness, 6);
    assert_eq!(history_seqs(&select(), &agent_id), Some(vec![6]));
    harness.relay.edit(|script| {
        assert_eq!(
            script.answered,
            vec![("after".to_owned(), Some(4)), ("after".to_owned(), Some(5))]
        )
    });
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_read_after_a_live_gap_recovers_the_missing_rows() {
    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    let select = || {
        harness.command(BridgeCommand::SelectAgent {
            agent_id: agent_id.clone(),
        })
    };
    set_host_end(&harness, 3);
    select();
    harness.wait_for("first history", |event| {
        history_ids(event, &agent_id).is_some()
    });

    // A live delivery jumps over 4 and 5 before the next read can pin a cursor.
    harness
        .relay
        .inject_event(live_timeline_row(&agent_id, 6, assistant_item("live 6")));
    harness.wait_for("live 6", |event| live_entry(event, &agent_id).is_some());
    harness.command(BridgeCommand::DeselectAgent);
    set_host_end(&harness, 7);
    harness.relay.edit(|script| {
        script.hold_containing = vec!["fetch_agent_timeline_response".to_owned()];
    });
    select();
    harness.relay.wait_held();
    harness.relay.edit(|script| {
        script.held.clear();
        script.hold_containing.clear();
    });
    harness.relay.sever();
    harness.wait_reconnected();
    let history = harness.wait_for("reconnect history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(history_seqs(&history, &agent_id), Some(vec![4, 5, 6, 7]));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_same_epoch_rollback_replays_only_fresh_live_rows() {
    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    let select = || {
        harness.command(BridgeCommand::SelectAgent {
            agent_id: agent_id.clone(),
        })
    };
    set_host_end(&harness, 6);
    select();
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("first history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!()
    };
    let mut rows = Vec::new();
    timeline::merge_history(&mut rows, entries);

    harness.command(BridgeCommand::DeselectAgent);
    set_host_end(&harness, 3);
    harness.relay.edit(|script| {
        script.hold_containing = vec!["fetch_agent_timeline_response".to_owned()];
    });
    select();
    harness.relay.wait_held();
    let send = |seq| {
        harness.relay.inject_event(live_timeline_row(
            &agent_id,
            seq,
            assistant_item(&format!("fresh {seq}")),
        ))
    };
    send(4); // Reuses a cached position.
    let mut metrics = live_timeline_row(&agent_id, 4, assistant_item(""));
    metrics["payload"]["event"]["turnMetrics"] = json!([{ "label": "Model", "value": "test" }]);
    harness.relay.inject_event(metrics);
    send(7); // Also serves as a barrier on the events connection.
    loop {
        let event = harness.wait_for("live row during rollback", |event| {
            live_entry(event, &agent_id).is_some()
        });
        let row = live_entry(&event, &agent_id).unwrap().clone();
        let done = row.body == "fresh 7";
        timeline::apply_live_row(&mut rows, row);
        if done {
            break;
        }
    }
    harness.relay.release_held();
    let reset = harness.wait_for("rollback reset", |event| is_reset(event, &agent_id));
    let BridgeEvent::AgentTimelineReset {
        keep_epoch,
        keep_after,
        ..
    } = reset
    else {
        unreachable!()
    };
    timeline::retain_after(&mut rows, keep_epoch.as_deref(), keep_after);
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("replacement history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!()
    };
    timeline::merge_history(&mut rows, entries);
    send(4); // Replay must already be remembered.
    send(5); // The old position must be free.
    send(8);
    let mut delivered = Vec::new();
    loop {
        let event = harness.wait_for("live rows after rollback", |event| {
            live_entry(event, &agent_id).is_some()
        });
        let row = live_entry(&event, &agent_id).unwrap().clone();
        if delivered.is_empty() {
            assert_eq!(row.body, "fresh 4");
            assert_eq!(row.turn_metrics.len(), 1);
            assert_eq!(row.turn_metrics[0].value, "test");
        }
        delivered.push(row.body.clone());
        let done = row.body == "fresh 8";
        timeline::apply_live_row(&mut rows, row);
        if done {
            break;
        }
    }
    let text = rows.iter().map(|row| row.body.as_str()).collect::<String>();
    assert!(
        text.contains("fresh 4") && text.contains("fresh 7"),
        "{text}"
    );
    assert!(
        !text.contains("host row 4") && !text.contains("host row 6"),
        "{text}"
    );
    assert_eq!(delivered, ["fresh 4", "fresh 7", "fresh 5", "fresh 8"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmatched_subscribe_reply_reconnects_and_loads_history() {
    let fake = fake_claude::find().expect("fake Claude");
    let harness = Harness::start(&fake, false, Duration::from_secs(5)).await;
    let agent_id = harness.create_agent().await;
    set_host_end(&harness, 3);
    harness.relay.edit(|script| {
        script.hold_containing = vec!["agent.timeline.set_subscription.response".to_owned()];
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness
        .relay
        .wait_held_count(1, "the timeline subscription response");
    harness.relay.edit(|script| {
        script.held.clear();
        script.hold_containing.clear();
    });
    harness.relay.inject_event(json!({
        "type": "agent.timeline.set_subscription.response",
        "payload": {"requestId":"wrong", "subscriptionId":"unknown", "agentIds":[agent_id]}
    }));
    harness.wait_for_within(Duration::from_secs(70), "the subscription timeout", |event| {
        matches!(event, BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) if reason.contains("購読がタイムアウトしました"))
    });
    harness.wait_for("reconnect history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    harness.shutdown().await;
}

/// Rows the host wrote while the agent was unselected stay missing until the reselection's
/// history read is shown. When a newer live row arrives first and the connection drops before
/// that read is answered, the catch-up after the reconnect still resumes after the shown rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_reselection_catch_up_resumes_after_the_shown_rows() {
    let Some(fake_claude) =
        require_fake_claude("an_interrupted_reselection_catch_up_resumes_after_the_shown_rows")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 10,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((1..=10).collect::<Vec<_>>())
    );

    // Unselected while the host writes 11..=16; the reselection's read is held.
    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 17,
        });
        script.answered.clear();
        script.hold_containing = vec!["\"fetch_agent_timeline_response\"".to_owned()];
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness
        .relay
        .wait_held_count(1, "the reselection's history read");
    // A newer row reaches the bridge live before that read is answered.
    harness.relay.inject_event(live_timeline_row(
        &agent_id,
        17,
        assistant_item("live row 17"),
    ));
    harness.wait_for("the live row 17", |event| {
        live_entry(event, &agent_id)
            .is_some_and(|entry| entry.position.as_ref().is_some_and(|p| p.seq == 17))
    });

    // The connection drops before the held read reaches the bridge.
    harness.relay.edit(|script| {
        script.held.clear();
        script.hold_containing.clear();
        script.answered.clear();
    });
    harness.relay.sever();
    harness.wait_reconnected();

    let history = harness.wait_for("the catch-up history", |event| {
        assert!(
            !is_reset(event, &agent_id),
            "no shown row is dropped: {event:?}"
        );
        history_ids(event, &agent_id).is_some()
    });
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![("after".to_owned(), Some(10))],
        "the catch-up resumes after the rows shown before the reselection"
    );
    assert_eq!(
        history_seqs(&history, &agent_id),
        Some((11..=17).collect::<Vec<_>>())
    );

    harness.shutdown().await;
}

/// Switching away from an agent and back while its first catch-up read is in flight sends a
/// second read from the same pinned cursor. The reply of the first read must not end the
/// catch-up: if the connection drops before the second reply, the catch-up after the reconnect
/// still resumes after the rows shown before, not after a newer live row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_read_reply_does_not_end_a_newer_catch_up() {
    let Some(fake_claude) =
        require_fake_claude("an_older_read_reply_does_not_end_a_newer_catch_up")
    else {
        return;
    };
    // Reads are held for longer than the default request timeout.
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(30)).await;
    let agent_id = harness.create_agent().await;
    let grow = |last: u64| {
        harness.relay.edit(|script| {
            script.host = Some(HostTimeline {
                epoch: "epoch-a".to_owned(),
                first: 1,
                last,
            });
        });
    };
    grow(10);
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let shown = harness.wait_for("the first history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(
        history_seqs(&shown, &agent_id),
        Some((1..=10).collect::<Vec<_>>())
    );

    // Two reselections while the host keeps writing. The control connection sends one read at
    // a time: the first is held, the second waits behind it with the same pinned cursor.
    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.hold_containing = vec!["\"fetch_agent_timeline_response\"".to_owned()];
    });
    grow(12);
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.relay.wait_held_count(1, "the first catch-up read");
    harness.command(BridgeCommand::DeselectAgent);
    grow(15);
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    // The bridge applies UI commands on its 20 ms poll; give it many polls to queue the second
    // read (nothing on the wire shows it while the first read blocks the control connection).
    tokio::time::sleep(Duration::from_millis(500)).await;

    // A newer row arrives live, then the first read's reply (rows 11..=12). The second read is
    // sent next and its reply held.
    grow(16);
    harness.relay.inject_event(live_timeline_row(
        &agent_id,
        16,
        assistant_item("live row 16"),
    ));
    harness.wait_for("the live row 16", |event| {
        live_entry(event, &agent_id)
            .is_some_and(|entry| entry.position.as_ref().is_some_and(|p| p.seq == 16))
    });
    harness.relay.release_held_containing("\"maxSeq\":12");
    let first = harness.wait_for("the first read's history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    assert_eq!(history_seqs(&first, &agent_id), Some(vec![11, 12]));
    harness.relay.wait_held_count(1, "the second catch-up read");

    // The connection drops before the second read's reply reaches the bridge.
    harness.relay.edit(|script| {
        script.held.clear();
        script.hold_containing.clear();
        script.answered.clear();
    });
    harness.relay.sever();
    harness.wait_reconnected();

    let history = harness.wait_for("the catch-up history", |event| {
        history_ids(event, &agent_id).is_some()
    });
    let answered = harness
        .relay
        .script
        .0
        .lock()
        .expect("relay script")
        .answered
        .clone();
    assert_eq!(
        answered,
        vec![("after".to_owned(), Some(10))],
        "the catch-up resumes from the pinned cursor, not after the live row"
    );
    assert_eq!(
        history_seqs(&history, &agent_id),
        Some((11..=16).collect::<Vec<_>>())
    );

    harness.shutdown().await;
}

/// The agent's current wire snapshot and placement, read through a direct daemon connection.
async fn agent_wire(harness: &Harness, agent_id: &str) -> (Value, Value) {
    let mut client = bounded(DaemonClient::connect(
        &harness.daemon.local_addr().to_string(),
        harness._daemon_home.path(),
        Duration::from_secs(2),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "timeline-epochs-test",
            "0",
            "timeline-epochs-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect");
    let request_id = new_request_id();
    let response = bounded(client.request(
        SessionInboundMessage::FetchAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.to_owned(),
        },
        &request_id,
    ))
    .await
    .expect("fetch agent should be answered");
    client.close().await;
    let SessionOutboundMessage::FetchAgentResponse { payload } = response else {
        panic!("unexpected fetch agent response: {response:?}");
    };
    let payload = serde_json::to_value(&payload).expect("fetch agent payload JSON");
    (payload["agent"].clone(), payload["project"].clone())
}

fn listed_title(event: &BridgeEvent, agent_id: &str) -> Option<String> {
    match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == agent_id)
            .map(|agent| agent.title.clone()),
        _ => None,
    }
}

/// The agent snapshot read before an agent's history is older than the directory updates that
/// arrive while the history loads (for example a permission the agent requests meanwhile). The
/// history reply must not put the older snapshot back over them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_reply_does_not_revert_a_newer_directory_update() {
    let Some(fake_claude) =
        require_fake_claude("a_history_reply_does_not_revert_a_newer_directory_update")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(30)).await;
    let agent_id = harness.create_agent().await;
    let (mut agent, project) = agent_wire(&harness, &agent_id).await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 5,
        });
        script.hold_containing = vec!["\"fetch_agent_timeline_response\"".to_owned()];
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    harness.relay.wait_held_count(1, "the history read");

    // The agent changes while its history loads; the directory subscription delivers it.
    agent["title"] = json!("Changed meanwhile");
    harness.relay.inject_event(json!({
        "type": "agent_update",
        "payload": { "kind": "upsert", "agent": agent, "project": project }
    }));
    harness.wait_for("the directory update", |event| {
        listed_title(event, &agent_id).as_deref() == Some("Changed meanwhile")
    });

    harness.relay.edit(|script| script.hold_containing.clear());
    harness.relay.release_held();
    let titles = std::cell::RefCell::new(Vec::new());
    harness.wait_for("the history", |event| {
        if let Some(title) = listed_title(event, &agent_id) {
            titles.borrow_mut().push(title);
        }
        history_ids(event, &agent_id).is_some()
    });
    let titles = titles.into_inner();
    assert!(
        titles.iter().all(|title| title == "Changed meanwhile"),
        "the history reply must not list the older snapshot: {titles:?}"
    );

    harness.shutdown().await;
}

/// A live row of the agent's turn `turn-1`.
pub(super) fn live_turn_row(agent_id: &str, seq: u64, item: Value) -> Value {
    let mut row = live_timeline_row(agent_id, seq, item);
    row["payload"]["event"]["turnId"] = json!("turn-1");
    row
}

/// Streamed assistant chunks of one message and the updates of one tool call reach the desktop
/// as separate live rows. Folded as upstream's reducer folds them, they show as one reply and one
/// tool row; a later catch-up whose projected tool row completes the call replaces that row in
/// place with the completed call, and nothing is shown twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streamed_chunks_and_tool_updates_fold_into_one_row_each() {
    let Some(fake_claude) =
        require_fake_claude("streamed_chunks_and_tool_updates_fold_into_one_row_each")
    else {
        return;
    };
    let harness = Harness::start(&fake_claude, false, Duration::from_secs(2)).await;
    let agent_id = harness.create_agent().await;
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 10,
        });
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } = harness
        .wait_for("the first history", |event| {
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!("the predicate matched a history");
    };
    let mut rows: Vec<TimelineEntry> = Vec::new();
    timeline::merge_history(&mut rows, entries);
    let shown_before = rows.len();

    let chunk =
        |text: &str| json!({ "type": "assistant_message", "text": text, "messageId": "m1" });
    // The running update at 14 shows output the completion replaces.
    let mut compiling = tool_call_item("running");
    compiling["detail"]["output"] = json!("Compiling krile-query");
    for (seq, item) in [
        (11, chunk("Hel")),
        (12, chunk("lo")),
        (13, tool_call_item("running")),
        (14, compiling),
    ] {
        harness
            .relay
            .inject_event(live_turn_row(&agent_id, seq, item));
        let event = harness.wait_for("the live row", |event| {
            live_entry(event, &agent_id)
                .is_some_and(|entry| entry.position.as_ref().is_some_and(|at| at.seq == seq))
        });
        let entry = live_entry(&event, &agent_id).expect("a live row").clone();
        assert_eq!(entry.turn_id.as_deref(), Some("turn-1"));
        timeline::apply_live_row(&mut rows, entry);
    }
    assert_eq!(
        rows.len(),
        shown_before + 2,
        "one reply and one tool row: {rows:?}"
    );
    let reply = &rows[shown_before];
    assert_eq!(reply.body, "Hello");
    assert_eq!(reply.id, format!("{agent_id}-epoch-a-11"));
    let tool = &rows[shown_before + 1];
    assert_eq!(tool.id, format!("{agent_id}-epoch-a-13"));
    assert_eq!(tool.body, "Tool call running");
    assert_eq!(
        tool.position.as_ref().map(|at| at.covers.clone()),
        Some(vec![(13, 14)])
    );

    // The call completes at 15 while the agent is not selected; the catch-up after 14 carries
    // the projected tool row at its anchor 13.
    let mut completed = timeline_row(13, "");
    completed["item"] = tool_call_item("completed");
    completed["item"]["detail"]["output"] = json!("test result: ok. 6 passed");
    completed["timestamp"] = json!("2026-12-11T09:15:00.000Z");
    completed["turnId"] = json!("turn-1");
    completed["seqEnd"] = json!(15);
    completed["sourceSeqRanges"] = json!([
        { "startSeq": 13, "endSeq": 13 },
        { "startSeq": 15, "endSeq": 15 }
    ]);
    harness.command(BridgeCommand::DeselectAgent);
    harness.relay.edit(|script| {
        script.host = Some(HostTimeline {
            epoch: "epoch-a".to_owned(),
            first: 1,
            last: 16,
        });
        script.host_rows = BTreeMap::from([(15, completed)]);
        script.answered.clear();
    });
    harness.command(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    let BridgeEvent::AgentTimelineHistory { entries, .. } =
        harness.wait_for("the catch-up history", |event| {
            assert!(
                !is_reset(event, &agent_id),
                "no shown row is dropped: {event:?}"
            );
            history_ids(event, &agent_id).is_some()
        })
    else {
        unreachable!("the predicate matched a history");
    };
    timeline::merge_history(&mut rows, entries);

    let bodies: Vec<&str> = rows[shown_before..]
        .iter()
        .map(|row| row.body.as_str())
        .collect();
    assert_eq!(bodies, ["Hello", "Tool call completed", "host row 16"]);
    let tool = &rows[shown_before + 1];
    assert_eq!(tool.id, format!("{agent_id}-epoch-a-13"));
    assert!(!tool.streaming, "the completed call no longer runs");
    // The projection is newer than the update at 14 it folds over: its output and time win.
    let call = tool.tool.as_ref().expect("a tool row");
    assert_eq!(call.detail.as_deref(), Some("test result: ok. 6 passed"));
    assert_eq!(tool.timestamp.as_deref(), Some("2026-12-11T09:15:00.000Z"));

    harness.shutdown().await;
}
