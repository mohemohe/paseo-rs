//! Owned agent delivery (upstream v0.20.3 `owned-subscriptions`): modern sources receive
//! agent streams and permission events only through `agent.timeline.set_subscription` and
//! `session.events.set_subscription`, tagged with the subscription id; legacy sources keep the
//! implicit broadcasts.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on frames read while waiting for one; a turn emits far fewer.
const MAX_FRAMES: usize = 512;

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn fake_claude_path() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let target_profile = executable.parent()?.parent()?;
    let binary = target_profile.join(format!(
        "paseo-agent-fake-claude{}",
        std::env::consts::EXE_SUFFIX
    ));
    binary.is_file().then_some(binary)
}

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    let path = fake_claude_path();
    if path.is_none() {
        eprintln!(
            "skipping {test_name}: paseo-agent-fake-claude is not present next to the test target directory"
        );
    }
    path
}

async fn start_test_daemon(home: &TempDir, fake_claude: Option<&PathBuf>) -> DaemonHandle {
    if let Some(fake_claude) = fake_claude {
        let config = json!({
            "agents": {
                "providers": {
                    "claude": {
                        "command": [fake_claude.to_string_lossy()]
                    }
                }
            }
        });
        std::fs::write(home.path().join("config.json"), config.to_string())
            .expect("write test daemon config");
    }
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("daemon should start")
}

async fn shutdown_cleanly(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("daemon shutdown should succeed");
}

async fn send_json(client: &mut ClientWebSocket, value: Value) {
    bounded(client.send(Message::text(value.to_string())))
        .await
        .expect("client write should succeed");
}

async fn send_session(client: &mut ClientWebSocket, message: Value) {
    send_json(client, json!({ "type": "session", "message": message })).await;
}

/// The next session message (the `message` of a `session` frame).
async fn next_session(client: &mut ClientWebSocket) -> Value {
    loop {
        let frame = bounded(client.next())
            .await
            .expect("websocket closed before a message arrived")
            .expect("websocket read should succeed");
        match frame {
            Message::Text(text) => {
                let root: Value = serde_json::from_str(&text).expect("daemon emitted valid JSON");
                if root.get("type").and_then(Value::as_str) == Some("session")
                    && let Some(message) = root.get("message")
                {
                    return message.clone();
                }
            }
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            Message::Close(frame) => panic!("websocket closed unexpectedly: {frame:?}"),
        }
    }
}

/// Reads session messages up to and including the first that matches `done`.
async fn collect_until(
    client: &mut ClientWebSocket,
    mut done: impl FnMut(&Value) -> bool,
) -> Vec<Value> {
    let mut messages = Vec::new();
    for _ in 0..MAX_FRAMES {
        let message = next_session(client).await;
        let finished = done(&message);
        messages.push(message);
        if finished {
            return messages;
        }
    }
    panic!("the expected message did not arrive; received {messages:?}");
}

fn message_type(message: &Value) -> Option<&str> {
    message.get("type").and_then(Value::as_str)
}

fn request_id(message: &Value) -> Option<&str> {
    message
        .pointer("/payload/requestId")
        .and_then(Value::as_str)
}

fn subscription_id(message: &Value) -> Option<&str> {
    message
        .pointer("/payload/subscriptionId")
        .and_then(Value::as_str)
}

fn stream_event_type(message: &Value) -> Option<&str> {
    (message_type(message) == Some("agent_stream"))
        .then(|| {
            message
                .pointer("/payload/event/type")
                .and_then(Value::as_str)
        })
        .flatten()
}

/// The reply of type `reply_type` to `request`.
async fn request(
    client: &mut ClientWebSocket,
    request: Value,
    reply_type: &str,
) -> (Value, Vec<Value>) {
    let id = request
        .get("requestId")
        .and_then(Value::as_str)
        .expect("requests carry a requestId")
        .to_owned();
    send_session(client, request).await;
    let mut messages = collect_until(client, |message| {
        request_id(message) == Some(id.as_str())
            && matches!(message_type(message), Some(kind) if kind == reply_type || kind == "rpc_error")
    })
    .await;
    let reply = messages.pop().expect("collect_until returns the reply");
    assert_eq!(
        message_type(&reply),
        Some(reply_type),
        "unexpected reply: {reply}"
    );
    (reply, messages)
}

/// Every session message the source received before the reply to a ping it sends now.
async fn drain_with_ping(client: &mut ClientWebSocket, id: &str) -> Vec<Value> {
    let (_, before) = request(client, json!({ "type": "ping", "requestId": id }), "pong").await;
    before
}

async fn connect(
    addr: SocketAddr,
    client_id: &str,
    capabilities: Option<Value>,
) -> (ClientWebSocket, Value) {
    let url = format!("ws://{addr}/ws");
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("websocket handshake should succeed");
    let mut hello = json!({
        "type": "hello",
        "clientId": client_id,
        "clientType": "cli",
        "protocolVersion": 1,
    });
    if let Some(capabilities) = capabilities {
        hello
            .as_object_mut()
            .expect("hello is an object")
            .insert("capabilities".to_owned(), capabilities);
    }
    send_json(&mut client, hello).await;
    let server_info = next_session(&mut client).await;
    assert_eq!(
        server_info
            .pointer("/payload/status")
            .and_then(Value::as_str),
        Some("server_info"),
        "the first session frame is server_info: {server_info}"
    );
    (client, server_info)
}

async fn connect_modern(addr: SocketAddr, client_id: &str) -> ClientWebSocket {
    connect(
        addr,
        client_id,
        Some(json!({ "owned_subscriptions": true })),
    )
    .await
    .0
}

async fn connect_legacy(addr: SocketAddr, client_id: &str) -> ClientWebSocket {
    connect(addr, client_id, None).await.0
}

/// A legacy source with an agent directory subscription: the implicit-broadcast path.
async fn connect_legacy_directory(addr: SocketAddr, client_id: &str) -> ClientWebSocket {
    let mut client = connect_legacy(addr, client_id).await;
    request(
        &mut client,
        json!({
            "type": "fetch_agents_request",
            "requestId": format!("{client_id}-agents"),
            "subscribe": {},
        }),
        "fetch_agents_response",
    )
    .await;
    client
}

async fn create_agent(
    client: &mut ClientWebSocket,
    request_id: &str,
    cwd: &str,
    fake_script: &str,
) -> String {
    let (reply, _) = request(
        client,
        json!({
            "type": "agent.create.request",
            "requestId": request_id,
            "config": { "provider": "claude", "cwd": cwd },
            "env": { "PASEO_FAKE_CLAUDE_SCRIPT": fake_script },
        }),
        "agent.create.response",
    )
    .await;
    assert!(
        reply.pointer("/payload/error").is_some_and(Value::is_null),
        "create should not fail: {reply}"
    );
    reply
        .pointer("/payload/agent/id")
        .and_then(Value::as_str)
        .expect("created agent id")
        .to_owned()
}

async fn send_prompt(client: &mut ClientWebSocket, request_id: &str, agent_id: &str) {
    let (reply, _) = request(
        client,
        json!({
            "type": "send_agent_message_request",
            "requestId": request_id,
            "agentId": agent_id,
            "text": "hello",
        }),
        "send_agent_message_response",
    )
    .await;
    assert_eq!(
        reply.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "send should be accepted: {reply}"
    );
}

async fn set_timeline_subscription(
    client: &mut ClientWebSocket,
    request_id: &str,
    agent_ids: &[&str],
) -> Value {
    request(
        client,
        json!({
            "type": "agent.timeline.set_subscription.request",
            "requestId": request_id,
            "agentIds": agent_ids,
        }),
        "agent.timeline.set_subscription.response",
    )
    .await
    .0
}

async fn set_events_subscription(
    client: &mut ClientWebSocket,
    request_id: &str,
    events: &[&str],
) -> Value {
    request(
        client,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": request_id,
            "events": events,
            "notifications": true,
        }),
        "session.events.set_subscription.response",
    )
    .await
    .0
}

async fn release(client: &mut ClientWebSocket, request_id: &str, subscription: &str) {
    let (reply, _) = request(
        client,
        json!({
            "type": "subscription.release.request",
            "requestId": request_id,
            "subscriptionId": subscription,
        }),
        "subscription.release.response",
    )
    .await;
    assert_eq!(subscription_id(&reply), Some(subscription));
}

/// Waits until a legacy directory source saw the agent's turn end: its `turn_completed`
/// stream event and then the `agent_status` idle that follows it. Every delivery of that
/// `turn_completed` has been queued by then.
async fn wait_for_legacy_turn_end(legacy: &mut ClientWebSocket, agent_id: &str) -> Vec<Value> {
    let mut completed = false;
    collect_until(legacy, |message| {
        let for_agent =
            message.pointer("/payload/agentId").and_then(Value::as_str) == Some(agent_id);
        if for_agent && stream_event_type(message) == Some("turn_completed") {
            completed = true;
        }
        completed
            && for_agent
            && message_type(message) == Some("agent_status")
            && message.pointer("/payload/status").and_then(Value::as_str) == Some("idle")
    })
    .await
}

fn agent_events(messages: &[Value]) -> Vec<&Value> {
    messages
        .iter()
        .filter(|message| {
            matches!(
                message_type(message),
                Some(
                    "agent_stream"
                        | "agent_status"
                        | "agent_permission_request"
                        | "agent_permission_resolved"
                        | "agent_attention_required"
                )
            )
        })
        .collect()
}

fn owned_id(reply: &Value) -> String {
    let id =
        subscription_id(reply).unwrap_or_else(|| panic!("modern replies carry an id: {reply}"));
    assert!(
        uuid::Uuid::parse_str(id).is_ok(),
        "subscription ids are host-assigned UUIDs: {reply}"
    );
    id.to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn modern_sources_receive_agent_streams_only_through_timeline_subscriptions() {
    let Some(fake) = require_fake_claude("modern timeline delivery") else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let handle = start_test_daemon(&home, Some(&fake)).await;
    let addr = handle.local_addr();
    let cwd = workdir.path().to_string_lossy().into_owned();

    let mut creator = connect_modern(addr, "creator").await;
    let mut viewer = connect_modern(addr, "viewer").await;
    let mut legacy = connect_legacy_directory(addr, "legacy").await;

    let agent_id = create_agent(&mut creator, "create", &cwd, "stream").await;

    // Unknown ids are accepted; ids come back deduplicated and sorted.
    let first = set_timeline_subscription(
        &mut viewer,
        "timeline-1",
        &["zz-missing-agent", agent_id.as_str(), "zz-missing-agent"],
    )
    .await;
    let mut expected_ids = vec![agent_id.clone(), "zz-missing-agent".to_owned()];
    expected_ids.sort();
    assert_eq!(
        first.pointer("/payload/agentIds"),
        Some(&json!(expected_ids)),
        "{first}"
    );
    let first_id = owned_id(&first);
    // An overlapping subscription is independent and gets its own id.
    let second = set_timeline_subscription(&mut viewer, "timeline-2", &[agent_id.as_str()]).await;
    let second_id = owned_id(&second);
    assert_ne!(first_id, second_id);

    send_prompt(&mut creator, "send-1", &agent_id).await;

    // The viewer gets each frame once per subscription, tagged with that subscription's id.
    let mut completed = std::collections::HashSet::new();
    let viewer_frames = collect_until(&mut viewer, |message| {
        if stream_event_type(message) == Some("turn_completed") {
            completed.insert(subscription_id(message).map(ToOwned::to_owned));
        }
        completed.len() == 2
    })
    .await;
    for id in [&first_id, &second_id] {
        let tagged: Vec<&str> = viewer_frames
            .iter()
            .filter(|message| subscription_id(message) == Some(id.as_str()))
            .filter_map(stream_event_type)
            .collect();
        assert!(tagged.contains(&"turn_started"), "{id}: {tagged:?}");
        assert!(tagged.contains(&"turn_completed"), "{id}: {tagged:?}");
    }
    for message in agent_events(&viewer_frames) {
        assert_eq!(
            message_type(message),
            Some("agent_stream"),
            "modern sources never get agent_status: {message}"
        );
        assert!(
            matches!(subscription_id(message), Some(id) if id == first_id || id == second_id),
            "owned frames are tagged: {message}"
        );
    }

    // The legacy directory source keeps the implicit untagged stream and agent_status.
    let legacy_frames = wait_for_legacy_turn_end(&mut legacy, &agent_id).await;
    let legacy_streams: Vec<&Value> = legacy_frames
        .iter()
        .filter(|message| message_type(message) == Some("agent_stream"))
        .collect();
    assert!(
        legacy_streams
            .iter()
            .any(|message| stream_event_type(message) == Some("turn_started")),
        "{legacy_frames:?}"
    );
    assert!(
        legacy_streams
            .iter()
            .all(|message| subscription_id(message).is_none()),
        "implicit frames are untagged: {legacy_frames:?}"
    );

    // The creator created and prompted the agent but holds no timeline subscription.
    let creator_frames = drain_with_ping(&mut creator, "creator-ping-1").await;
    assert!(
        agent_events(&creator_frames).is_empty(),
        "a modern source without subscriptions gets no agent events: {creator_frames:?}"
    );

    // Make-before-break shrink to an empty set, then release both earlier subscriptions.
    release(&mut viewer, "release-2", &second_id).await;
    let empty = set_timeline_subscription(&mut viewer, "timeline-3", &[]).await;
    assert_eq!(empty.pointer("/payload/agentIds"), Some(&json!([])));
    owned_id(&empty);
    release(&mut viewer, "release-1", &first_id).await;

    send_prompt(&mut creator, "send-2", &agent_id).await;
    wait_for_legacy_turn_end(&mut legacy, &agent_id).await;
    let viewer_frames = drain_with_ping(&mut viewer, "viewer-ping").await;
    assert!(
        agent_events(&viewer_frames).is_empty(),
        "an empty timeline subscription delivers nothing: {viewer_frames:?}"
    );
    let creator_frames = drain_with_ping(&mut creator, "creator-ping-2").await;
    assert!(
        agent_events(&creator_frames).is_empty(),
        "{creator_frames:?}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_event_subscriptions_deliver_permission_events() {
    let Some(fake) = require_fake_claude("session event delivery") else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let handle = start_test_daemon(&home, Some(&fake)).await;
    let addr = handle.local_addr();
    let cwd = workdir.path().to_string_lossy().into_owned();

    let mut creator = connect_modern(addr, "creator").await;
    let mut watcher = connect_modern(addr, "watcher").await;
    let mut legacy = connect_legacy_directory(addr, "legacy").await;

    let kept = set_events_subscription(
        &mut watcher,
        "events-1",
        &["agent_permission_request", "agent_permission_resolved"],
    )
    .await;
    let kept_id = owned_id(&kept);
    let released = set_events_subscription(
        &mut watcher,
        "events-2",
        &["agent_permission_request", "status.server_info"],
    )
    .await;
    let released_id = owned_id(&released);
    assert_ne!(kept_id, released_id);
    release(&mut watcher, "release-events-2", &released_id).await;

    let agent_id = create_agent(&mut creator, "create", &cwd, "permission-allow").await;
    send_prompt(&mut creator, "send", &agent_id).await;

    let watcher_frames = collect_until(&mut watcher, |message| {
        message_type(message) == Some("agent_permission_request")
    })
    .await;
    let permission = watcher_frames.last().expect("permission request").clone();
    assert_eq!(subscription_id(&permission), Some(kept_id.as_str()));
    assert_eq!(
        permission
            .pointer("/payload/agentId")
            .and_then(Value::as_str),
        Some(agent_id.as_str())
    );
    assert_eq!(
        permission
            .pointer("/payload/request/name")
            .and_then(Value::as_str),
        Some("Bash")
    );
    let permission_id = permission
        .pointer("/payload/request/id")
        .and_then(Value::as_str)
        .expect("permission request id")
        .to_owned();

    // The legacy source still receives the implicit broadcast, untagged.
    let legacy_frames = collect_until(&mut legacy, |message| {
        message_type(message) == Some("agent_permission_request")
    })
    .await;
    assert!(subscription_id(legacy_frames.last().expect("legacy permission")).is_none());

    // The creator has no event subscription: it learns about the prompt from the agent.
    let (waited, creator_frames) = request(
        &mut creator,
        json!({
            "type": "wait_for_finish_request",
            "requestId": "wait-permission",
            "agentId": agent_id,
            "timeoutMs": 5000,
        }),
        "wait_for_finish_response",
    )
    .await;
    assert_eq!(
        waited.pointer("/payload/status").and_then(Value::as_str),
        Some("permission"),
        "{waited}"
    );
    assert_eq!(
        waited
            .pointer("/payload/final/pendingPermissions/0/id")
            .and_then(Value::as_str),
        Some(permission_id.as_str())
    );
    assert!(
        agent_events(&creator_frames).is_empty(),
        "{creator_frames:?}"
    );

    // A modern permission response is answered by its own reply, which carries no id.
    let (resolved, _) = request(
        &mut creator,
        json!({
            "type": "agent_permission_response",
            "agentId": agent_id,
            "requestId": permission_id,
            "response": { "behavior": "allow" },
        }),
        "agent_permission_resolved",
    )
    .await;
    assert!(subscription_id(&resolved).is_none(), "{resolved}");
    assert_eq!(
        resolved
            .pointer("/payload/resolution/behavior")
            .and_then(Value::as_str),
        Some("allow")
    );

    let watcher_frames = collect_until(&mut watcher, |message| {
        message_type(message) == Some("agent_permission_resolved")
    })
    .await;
    let resolution = watcher_frames.last().expect("resolution");
    assert_eq!(subscription_id(resolution), Some(kept_id.as_str()));
    assert_eq!(request_id(resolution), Some(permission_id.as_str()));
    assert!(
        watcher_frames
            .iter()
            .all(|message| message_type(message) != Some("agent_permission_request")),
        "the released subscription delivers no second copy: {watcher_frames:?}"
    );
    let legacy_frames = collect_until(&mut legacy, |message| {
        message_type(message) == Some("agent_permission_resolved")
    })
    .await;
    assert!(subscription_id(legacy_frames.last().expect("legacy resolution")).is_none());

    let (waited, _) = request(
        &mut creator,
        json!({
            "type": "wait_for_finish_request",
            "requestId": "wait-idle",
            "agentId": agent_id,
            "timeoutMs": 5000,
        }),
        "wait_for_finish_response",
    )
    .await;
    assert_eq!(
        waited.pointer("/payload/status").and_then(Value::as_str),
        Some("idle"),
        "{waited}"
    );
    assert!(waited.pointer("/payload/error").is_some_and(Value::is_null));

    let watcher_frames = drain_with_ping(&mut watcher, "watcher-ping").await;
    assert!(
        watcher_frames
            .iter()
            .all(|message| !matches!(message_type(message), Some("agent_stream" | "agent_status"))),
        "event subscriptions deliver no streams: {watcher_frames:?}"
    );
    let creator_frames = drain_with_ping(&mut creator, "creator-ping").await;
    assert!(
        agent_events(&creator_frames).is_empty(),
        "{creator_frames:?}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fetch_agent_timeline_pages_the_stored_timeline() {
    let Some(fake) = require_fake_claude("timeline fetch") else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let handle = start_test_daemon(&home, Some(&fake)).await;
    let addr = handle.local_addr();
    let cwd = workdir.path().to_string_lossy().into_owned();

    let mut client = connect_modern(addr, "fetcher").await;
    let agent_id = create_agent(&mut client, "create", &cwd, "stream").await;
    let subscription =
        set_timeline_subscription(&mut client, "timeline", &[agent_id.as_str()]).await;
    let subscription = owned_id(&subscription);
    send_prompt(&mut client, "send", &agent_id).await;
    let frames = collect_until(&mut client, |message| {
        stream_event_type(message) == Some("turn_completed")
    })
    .await;
    let streamed: Vec<(String, u64)> = frames
        .iter()
        .filter(|message| subscription_id(message) == Some(subscription.as_str()))
        .filter_map(|message| {
            Some((
                message.pointer("/payload/epoch")?.as_str()?.to_owned(),
                message.pointer("/payload/seq")?.as_u64()?,
            ))
        })
        .collect();
    let (epoch, last_seq) = streamed
        .last()
        .cloned()
        .expect("timeline rows were streamed");

    let fetch = |request_id: &str, extra: Value| {
        let mut message = json!({
            "type": "fetch_agent_timeline_request",
            "requestId": request_id,
            "agentId": agent_id,
        });
        if let (Some(message), Some(extra)) = (message.as_object_mut(), extra.as_object()) {
            message.extend(extra.clone());
        }
        message
    };

    let (tail, _) = request(
        &mut client,
        fetch(
            "tail",
            json!({ "direction": "tail", "projection": "projected" }),
        ),
        "fetch_agent_timeline_response",
    )
    .await;
    let payload = tail.get("payload").expect("payload");
    assert!(payload.get("error").is_some_and(Value::is_null), "{tail}");
    assert_eq!(
        payload.pointer("/agent/id").and_then(Value::as_str),
        Some(agent_id.as_str())
    );
    assert_eq!(payload.get("direction"), Some(&json!("tail")));
    assert_eq!(payload.get("projection"), Some(&json!("projected")));
    assert_eq!(
        payload.get("epoch").and_then(Value::as_str),
        Some(epoch.as_str())
    );
    assert_eq!(
        payload.pointer("/window/maxSeq").and_then(Value::as_u64),
        Some(last_seq),
        "{tail}"
    );
    assert_eq!(
        payload.pointer("/endCursor/seq").and_then(Value::as_u64),
        Some(last_seq)
    );
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .expect("entries");
    assert!(!entries.is_empty(), "{tail}");
    assert_eq!(
        entries
            .last()
            .and_then(|entry| entry.get("seqEnd"))
            .and_then(Value::as_u64),
        Some(last_seq)
    );

    let (newest, _) = request(
        &mut client,
        fetch("tail-1", json!({ "direction": "tail", "limit": 1 })),
        "fetch_agent_timeline_response",
    )
    .await;
    let newest_entries = newest
        .pointer("/payload/entries")
        .and_then(Value::as_array)
        .expect("entries");
    assert_eq!(newest_entries.len(), 1, "{newest}");
    if newest.pointer("/payload/hasOlder").and_then(Value::as_bool) == Some(true) {
        let start = newest
            .pointer("/payload/startCursor")
            .cloned()
            .expect("a page with rows has a start cursor");
        let (older, _) = request(
            &mut client,
            fetch(
                "before",
                json!({ "direction": "before", "cursor": start, "limit": 0 }),
            ),
            "fetch_agent_timeline_response",
        )
        .await;
        let older_entries = older
            .pointer("/payload/entries")
            .and_then(Value::as_array)
            .expect("entries");
        assert!(!older_entries.is_empty(), "{older}");
        assert_eq!(
            older.pointer("/payload/hasNewer").and_then(Value::as_bool),
            Some(true),
            "{older}"
        );
        let start_seq = start
            .get("seq")
            .and_then(Value::as_u64)
            .expect("cursor seq");
        assert!(
            older_entries
                .iter()
                .all(|entry| entry.get("seqEnd").and_then(Value::as_u64) < Some(start_seq)),
            "{older}"
        );
    }

    let (missing, _) = request(
        &mut client,
        json!({
            "type": "fetch_agent_timeline_request",
            "requestId": "missing",
            "agentId": "no-such-agent",
        }),
        "fetch_agent_timeline_response",
    )
    .await;
    assert!(
        missing
            .pointer("/payload/agent")
            .is_some_and(Value::is_null),
        "{missing}"
    );
    assert_eq!(
        missing.pointer("/payload/error").and_then(Value::as_str),
        Some("Agent not found: no-such-agent")
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_replies_follow_the_source_kind() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home, None).await;
    let addr = handle.local_addr();

    let (mut modern, server_info) =
        connect(addr, "modern", Some(json!({ "owned_subscriptions": true }))).await;
    for feature in [
        "ownedSubscriptions",
        "selectiveAgentTimeline",
        "explicitEventSubscriptions",
    ] {
        assert_eq!(
            server_info.pointer(&format!("/payload/features/{feature}")),
            Some(&json!(true)),
            "server_info advertises {feature}: {server_info}"
        );
    }

    // A modern source must send a request id.
    let (rejected, _) = request(
        &mut modern,
        json!({
            "type": "agent.timeline.set_subscription.request",
            "requestId": "",
            "agentIds": [],
        }),
        "rpc_error",
    )
    .await;
    assert_eq!(
        rejected.pointer("/payload/error").and_then(Value::as_str),
        Some("Request failed: Owned subscriptions require a requestId")
    );
    assert_eq!(
        rejected.pointer("/payload/code").and_then(Value::as_str),
        Some("handler_error")
    );

    // An unknown agent's wait settles immediately as an error.
    let (waited, _) = request(
        &mut modern,
        json!({
            "type": "wait_for_finish_request",
            "requestId": "wait-missing",
            "agentId": "no-such-agent",
        }),
        "wait_for_finish_response",
    )
    .await;
    assert_eq!(
        waited.pointer("/payload/status").and_then(Value::as_str),
        Some("error")
    );
    assert!(waited.pointer("/payload/final").is_some_and(Value::is_null));

    // Legacy sources get the replies without a subscription id; a second request replaces
    // the first in the same slot, so releasing the first id finds nothing but still answers.
    let mut legacy = connect_legacy(addr, "legacy").await;
    let first =
        set_events_subscription(&mut legacy, "events-1", &["agent_permission_request"]).await;
    assert!(subscription_id(&first).is_none(), "{first}");
    let second =
        set_events_subscription(&mut legacy, "events-2", &["agent_permission_resolved"]).await;
    assert!(subscription_id(&second).is_none(), "{second}");
    let timeline = set_timeline_subscription(&mut legacy, "timeline", &["agent-a"]).await;
    assert!(subscription_id(&timeline).is_none(), "{timeline}");
    release(&mut legacy, "release-unknown", "not-a-subscription").await;

    shutdown_cleanly(handle).await;
}
