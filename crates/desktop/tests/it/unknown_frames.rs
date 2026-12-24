//! Frames the desktop cannot decode do not disconnect it. Upstream's client logs and drops a text
//! frame it does not recognize (an unknown message type, an unknown agent stream event, a newer
//! envelope, a response to a request it never sent) and keeps the connection; the bridge must do
//! the same, or a newer daemon would put it in a reconnect loop.
//!
//! The bridge connects through an in-test WebSocket relay that forwards both directions byte for
//! byte and injects such frames right after the daemon's `server_info` on every connection. The
//! daemon runs in-process under a temporary home; the bridge has its own temporary home whose
//! `paseo.pid` points at the relay. Every wait is bounded.

use crate::offline_daemon;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::ConnectionStatus;
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

/// Valid JSON a newer daemon may send that this protocol version does not decode.
const INJECTED_FRAMES: [&str; 6] = [
    r#"{"type":"session","message":{"type":"future.event","payload":{"value":1}}}"#,
    r#"{"type":"session","message":{"type":"agent_stream","payload":{"agentId":"agent-from-the-future","timestamp":"2026-01-01T00:00:00.000Z","event":{"type":"future_stream_event"}}}}"#,
    r#"{"type":"session","message":{"type":"status","payload":{"status":"error","message":"Invalid message"}}}"#,
    r#"{"type":"session","message":{"type":"agent_update","payload":{"kind":"future_kind","agentId":"agent-from-the-future"}}}"#,
    r#"{"type":"session","message":{"type":"future.request.response","payload":{"requestId":"a-request-this-client-never-sent","value":true}}}"#,
    r#"{"type":"future.envelope","payload":{}}"#,
];

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("test daemon should start")
}

/// An unmasked server-to-client WebSocket text frame (RFC 6455 section 5.2).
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

/// The length of the complete frame at the start of `bytes`, once all of it has arrived.
fn complete_frame_length(bytes: &[u8]) -> Option<usize> {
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
    let total = header + if masked { 4 } else { 0 } + payload;
    (bytes.len() >= total).then_some(total)
}

/// Forwards the daemon's upgrade response as soon as it arrives (the client sends its hello only
/// after it), then all frames up to `server_info`, then injects [`INJECTED_FRAMES`] and relays
/// the rest unchanged.
fn relay_daemon_to_client(
    mut daemon: TcpStream,
    mut client: TcpStream,
    injected_connections: &AtomicUsize,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    let mut read_more = |buffer: &mut Vec<u8>| match daemon.read(&mut chunk) {
        Ok(0) | Err(_) => false,
        Ok(read) => {
            buffer.extend_from_slice(&chunk[..read]);
            true
        }
    };
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if !read_more(&mut buffer) {
            return;
        }
    };
    if client.write_all(&buffer[..header_end]).is_err() {
        return;
    }
    buffer.drain(..header_end);
    let first_frame_end = loop {
        let Some(length) = complete_frame_length(&buffer) else {
            if !read_more(&mut buffer) {
                return;
            }
            continue;
        };
        if String::from_utf8_lossy(&buffer[..length]).contains("server_info") {
            break length;
        }
        // The client answers a challenge first.
        if client.write_all(&buffer[..length]).is_err() {
            return;
        }
        buffer.drain(..length);
    };
    let mut forwarded = buffer[..first_frame_end].to_vec();
    for frame in INJECTED_FRAMES {
        forwarded.extend(text_frame(frame));
    }
    forwarded.extend_from_slice(&buffer[first_frame_end..]);
    // Counted before the write, so the count is visible once the bridge has read the frames.
    injected_connections.fetch_add(1, Ordering::SeqCst);
    if client.write_all(&forwarded).is_err() {
        return;
    }
    let _ = std::io::copy(&mut daemon, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Both);
}

/// Starts the relay on an ephemeral loopback port and returns its address.
fn start_relay(daemon: String, injected_connections: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
    let address = listener.local_addr().expect("relay address").to_string();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let Ok(upstream) = TcpStream::connect(&daemon) else {
                continue;
            };
            let (Ok(mut client_reader), Ok(mut upstream_writer)) =
                (client.try_clone(), upstream.try_clone())
            else {
                continue;
            };
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut client_reader, &mut upstream_writer);
                let _ = upstream_writer.shutdown(std::net::Shutdown::Both);
            });
            let injected_connections = injected_connections.clone();
            std::thread::spawn(move || {
                relay_daemon_to_client(upstream, client, &injected_connections);
            });
        }
    });
    address
}

/// Waits for a matching event; any disconnect or error event fails the test.
fn wait_without_errors(
    events: &Receiver<BridgeEvent>,
    waiting_for: &str,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {waiting_for}"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) if predicate(&event) => return event,
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("unrecognized frames must not disconnect the bridge: {reason}")
            }
            Ok(BridgeEvent::Error { title, message }) => {
                panic!("unrecognized frames must not surface errors: {title}: {message}")
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before {waiting_for}")
            }
        }
    }
}

fn workspace_create_request(request_id: String, path: &std::path::Path) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id,
        idempotency_key: None,
        title: None,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background: None,
        caller_agent_id: None,
        source: WorkspaceCreateSource::Directory {
            path: path.to_string_lossy().into_owned(),
            project_id: None,
        },
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrecognized_daemon_frames_do_not_disconnect_the_bridge() {
    let daemon_home = tempfile::tempdir().expect("temporary daemon home");
    let bridge_home = tempfile::tempdir().expect("temporary bridge home");
    let workspace_dir = tempfile::tempdir().expect("temporary workspace directory");
    let daemon = start_test_daemon(&daemon_home).await;
    let endpoint = daemon.local_addr().to_string();

    let injected_connections = Arc::new(AtomicUsize::new(0));
    let relay = start_relay(endpoint.clone(), injected_connections.clone());
    paseo_core::acquire_pid_lock(
        bridge_home.path(),
        Some(relay.as_str()),
        Some(u64::from(std::process::id())),
    )
    .expect("publish the relay as the bridge home's daemon");

    let bridge: BridgeHandle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            home: bridge_home.path().to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            usage_reports: true,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");

    let connected = wait_without_errors(&bridge.events, "the bridge to connect", |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    assert_eq!(
        connected,
        BridgeEvent::ConnectionChanged(ConnectionStatus::Connected {
            endpoint: relay.clone()
        })
    );
    // The bootstrap directory (events connection) and the plugin list (control connection)
    // arrive in either order.
    let mut directory_seen = false;
    let mut plugins_seen = false;
    while !(directory_seen && plugins_seen) {
        match wait_without_errors(
            &bridge.events,
            "the bootstrap directory and plugin list",
            |event| {
                matches!(
                    event,
                    BridgeEvent::Directory { .. } | BridgeEvent::PluginList { .. }
                )
            },
        ) {
            BridgeEvent::Directory { .. } => directory_seen = true,
            _ => plugins_seen = true,
        }
    }
    // The events, control, timeline and composer connections each received the unrecognized frames.
    let deadline = Instant::now() + TEST_TIMEOUT;
    while injected_connections.load(Ordering::SeqCst) < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        injected_connections.load(Ordering::SeqCst),
        4,
        "every bridge connection received the unrecognized frames"
    );

    // The events connection still delivers updates after the unrecognized frames.
    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        daemon_home.path(),
        Duration::from_secs(2),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "unknown-frames-test",
            "0",
            "unknown-frames-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect");
    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), workspace_dir.path()),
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
    wait_without_errors(
        &bridge.events,
        "the created workspace",
        |event| match event {
            BridgeEvent::Directory { workspaces } => workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id),
            _ => false,
        },
    );

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    client.close().await;
    bounded(daemon.shutdown())
        .await
        .expect("test daemon should shut down");
}
