use crate::fake_claude;
use crate::paseo_tools::Fixture;
use std::fmt::Write as _;

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_client::{ClientIdentity, DaemonClient};
use paseo_core::Utf16Text;
use paseo_core::agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, EnqueueStoreInput, EnqueueStoreResult, QueuedMessageState,
    QueuedMessageUrgency, create_sqlite_agent_message_queue_store,
};
use paseo_core::database::open_paseo_database;
use paseo_core::timeline::TIMELINE_SCHEMA;
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    ActiveTurnBehavior, AgentQueueDelta, AgentQueueMissReason, ClientType, QueuedMessageSender,
    QueuedMessageState as QueueState, SessionOutboundMessage, SyncCursor, SyncMode, SyncReason,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    fake_claude::find()
        .map_err(|error| eprintln!("skipping {test_name}: {error}"))
        .ok()
}

fn write_fake_claude_config(home: &TempDir, fake_claude: &std::path::Path) {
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

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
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

async fn receive_json(client: &mut ClientWebSocket) -> Value {
    loop {
        let message = bounded(client.next())
            .await
            .expect("websocket closed before a message arrived")
            .expect("websocket read should succeed");
        match message {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("daemon emitted valid JSON");
            }
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            Message::Close(frame) => panic!("websocket closed unexpectedly: {frame:?}"),
        }
    }
}

fn hello_message(session_permissions: Option<Value>) -> Value {
    let mut hello = json!({
        "type": "hello",
        "clientId": "agent-turns-test",
        "clientType": "cli",
        "protocolVersion": 1,
    });
    if let Some(session_permissions) = session_permissions {
        hello
            .as_object_mut()
            .expect("hello is an object")
            .insert("sessionPermissions".to_owned(), session_permissions);
    }
    hello
}

async fn connect_with_hello_message(addr: SocketAddr, hello: Value) -> ClientWebSocket {
    let url = format!("ws://{addr}/ws");
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("websocket handshake should succeed");
    send_json(&mut client, hello).await;
    let first = receive_json(&mut client).await;
    assert_eq!(
        first.pointer("/message/type").and_then(Value::as_str),
        Some("status"),
        "first session frame should be server status: {first}"
    );
    client
}

async fn connect_with_hello(addr: SocketAddr) -> ClientWebSocket {
    connect_with_hello_message(addr, hello_message(None)).await
}

async fn connect_with_session_permissions(
    addr: SocketAddr,
    session_permissions: Value,
) -> ClientWebSocket {
    connect_with_hello_message(addr, hello_message(Some(session_permissions))).await
}

async fn send_session_message(client: &mut ClientWebSocket, message: Value) {
    send_json(client, json!({ "type": "session", "message": message })).await;
}

async fn receive_session_message(client: &mut ClientWebSocket) -> Value {
    for _ in 0..32 {
        let root = receive_json(client).await;
        if root.get("type").and_then(Value::as_str) == Some("session")
            && let Some(message) = root.get("message")
        {
            return message.clone();
        }
    }
    panic!("did not receive a session message");
}

async fn receive_session_type(client: &mut ClientWebSocket, expected_type: &str) -> Value {
    for _ in 0..32 {
        let message = receive_session_message(client).await;
        if message.get("type").and_then(Value::as_str) == Some(expected_type) {
            return message;
        }
    }
    panic!("did not receive session message type {expected_type}");
}

fn create_agent_message(
    request_id: &str,
    cwd: &str,
    fake_script: &str,
    initial_prompt: Option<&str>,
) -> Value {
    let mut message = json!({
        "type": "agent.create.request",
        "requestId": request_id,
        "config": {
            "provider": "claude",
            "cwd": cwd,
        },
        "env": {
            "PASEO_FAKE_CLAUDE_SCRIPT": fake_script,
        }
    });
    if let Some(prompt) = initial_prompt {
        message
            .as_object_mut()
            .expect("create message is an object")
            .insert("initialPrompt".to_owned(), Value::String(prompt.to_owned()));
    }
    message
}

async fn create_agent(
    client: &mut ClientWebSocket,
    request_id: &str,
    cwd: &str,
    fake_script: &str,
) -> String {
    create_agent_with_message(
        client,
        request_id,
        create_agent_message(request_id, cwd, fake_script, None),
    )
    .await
}

async fn create_agent_with_message(
    client: &mut ClientWebSocket,
    request_id: &str,
    message: Value,
) -> String {
    send_session_message(client, message).await;
    for _ in 0..32 {
        let message = receive_session_message(client).await;
        if message.get("type").and_then(Value::as_str) != Some("agent.create.response") {
            continue;
        }
        let payload = message.get("payload").expect("create response payload");
        assert_eq!(
            payload.get("requestId").and_then(Value::as_str),
            Some(request_id)
        );
        assert!(
            payload.get("error").is_some_and(Value::is_null),
            "create should not fail: {payload}"
        );
        return payload
            .pointer("/agent/id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("create response should include an agent id: {payload}"))
            .to_owned();
    }
    panic!("did not receive agent.create.response");
}

async fn start_fake_daemon() -> (TempDir, TempDir, DaemonHandle) {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let fake = require_fake_claude("agent turn integration test")
        .expect("required after caller checked availability");
    write_fake_claude_config(&home, &fake);
    let handle = start_test_daemon(&home).await;
    (home, workdir, handle)
}

async fn send_prompt(client: &mut ClientWebSocket, request_id: &str, agent_id: &str, text: &str) {
    send_prompt_with_message_id(client, request_id, agent_id, text, None).await;
}

async fn send_prompt_with_message_id(
    client: &mut ClientWebSocket,
    request_id: &str,
    agent_id: &str,
    text: &str,
    message_id: Option<&str>,
) {
    send_prompt_with_message_id_and_behavior(client, request_id, agent_id, text, message_id, None)
        .await;
}

async fn send_prompt_with_message_id_and_behavior(
    client: &mut ClientWebSocket,
    request_id: &str,
    agent_id: &str,
    text: &str,
    message_id: Option<&str>,
    active_turn_behavior: Option<&str>,
) {
    let mut message = json!({
        "type": "send_agent_message_request",
        "requestId": request_id,
        "agentId": agent_id,
        "text": text,
    });
    if let Some(message_id) = message_id {
        message
            .as_object_mut()
            .expect("send message is an object")
            .insert("messageId".to_owned(), Value::String(message_id.to_owned()));
    }
    if let Some(active_turn_behavior) = active_turn_behavior {
        message
            .as_object_mut()
            .expect("send message is an object")
            .insert(
                "activeTurnBehavior".to_owned(),
                Value::String(active_turn_behavior.to_owned()),
            );
    }
    send_session_message(client, message).await;
}

async fn receive_send_response(client: &mut ClientWebSocket, request_id: &str) -> Value {
    for _ in 0..32 {
        let message = receive_session_message(client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some(request_id)
        {
            return message;
        }
    }
    panic!("did not receive send_agent_message_response for {request_id}");
}

async fn assert_direct_send_follows_queue_owner(
    client: &mut ClientWebSocket,
    agent_id: &str,
    message_id: &str,
    text: &str,
    conflict_request_id: &str,
    retry_request_id: &str,
) {
    send_prompt_with_message_id_and_behavior(
        client,
        conflict_request_id,
        agent_id,
        "changed direct prompt",
        Some(message_id),
        None,
    )
    .await;
    let conflict = receive_send_response(client, conflict_request_id).await;
    assert_eq!(
        conflict
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "changed direct reuse should be rejected: {conflict}"
    );
    assert_eq!(
        conflict.pointer("/payload/error").and_then(Value::as_str),
        Some("agent_request_key_conflict")
    );

    send_prompt_with_message_id_and_behavior(
        client,
        retry_request_id,
        agent_id,
        text,
        Some(message_id),
        None,
    )
    .await;
    let retry = receive_send_response(client, retry_request_id).await;
    assert_eq!(
        retry.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "matching direct retry should be accepted without dispatch: {retry}"
    );
    assert_eq!(
        retry
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "matching direct retry should return the queued delivery status: {retry}"
    );
    assert_eq!(
        retry.pointer("/payload/messageId").and_then(Value::as_str),
        Some(message_id),
        "matching direct retry should return the queued message id: {retry}"
    );
    assert_eq!(
        retry
            .pointer("/payload/activeTurnBehavior")
            .and_then(Value::as_str),
        Some("interrupt"),
        "matching direct retry should return the queue row behavior: {retry}"
    );
    assert_eq!(
        retry.pointer("/payload/guidance").and_then(Value::as_str),
        Some("Interrupting the running turn. A new turn starts with your message."),
        "matching direct retry should return the queued guidance: {retry}"
    );
    assert!(
        retry.pointer("/payload/error").is_some_and(Value::is_null),
        "matching direct retry should not report an error: {retry}"
    );
}

fn is_stream_event(message: &Value, event_type: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some("agent_stream")
        && message
            .pointer("/payload/event/type")
            .and_then(Value::as_str)
            == Some(event_type)
}

fn is_status(message: &Value, status: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some("agent_status")
        && message.pointer("/payload/status").and_then(Value::as_str) == Some(status)
}

fn recorded_frames(record_dir: &std::path::Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(record_dir.join("stdin.jsonl")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn recorded_user_frames(record_dir: &std::path::Path) -> Vec<Value> {
    recorded_frames(record_dir)
        .into_iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("user"))
        .collect()
}

fn recorded_user_prompts(record_dir: &std::path::Path, text: &str) -> usize {
    recorded_user_frames(record_dir)
        .into_iter()
        .filter(|frame| {
            frame
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                == Some(text)
        })
        .count()
}

async fn wait_for_recorded_user_frames(record_dir: &std::path::Path, minimum: usize) {
    bounded(async {
        loop {
            if recorded_user_frames(record_dir).len() >= minimum {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn wait_for_recorded_control_request(record_dir: &std::path::Path, subtype: &str) {
    bounded(async {
        loop {
            let observed = recorded_frames(record_dir).into_iter().any(|frame| {
                frame.get("type").and_then(Value::as_str) == Some("control_request")
                    && frame.pointer("/request/subtype").and_then(Value::as_str) == Some(subtype)
            });
            if observed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn wait_for_recorded_user_prompt(record_dir: &std::path::Path, text: &str) {
    bounded(async {
        loop {
            if recorded_user_prompts(record_dir, text) >= 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

fn direct_interrupt_fingerprint(text: &str) -> String {
    let prompt = serde_json::to_string(text).expect("test prompt serializes");
    let canonical = format!("{{\"activeTurnBehavior\":\"interrupt\",\"prompt\":{prompt}}}");
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

fn initialize_agent_database(home: &TempDir) {
    let database = open_paseo_database(home.path(), &[TIMELINE_SCHEMA, AGENT_MESSAGE_QUEUE_SCHEMA])
        .expect("initialize the agent database schemas");
    database
        .close()
        .expect("close the initialized agent database");
}

fn enqueue_interrupt_owned_message(home: &TempDir, agent_id: &str, message_id: &str, text: &str) {
    seed_interrupt(home, agent_id, message_id, text, None);
}

fn seed_interrupt(
    home: &TempDir,
    agent_id: &str,
    message_id: &str,
    text: &str,
    mode: Option<&str>,
) {
    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA])
        .expect("open test agent queue database");
    let result = create_sqlite_agent_message_queue_store(&database)
        .enqueue(&EnqueueStoreInput {
            author: None,
            id: Utf16Text::from(message_id),
            recipient_id: agent_id.to_owned(),
            enqueued_at: "2026-01-01T00:00:00.000Z".to_owned(),
            text: Utf16Text::from(text),
            attachments: Vec::new(),
            source: None,
            session_mode: mode.map(Utf16Text::from),
            provider_switch: None,
            unarchive: false,
            clear_pending_permissions: false,
            urgency: Some(QueuedMessageUrgency::Interrupt),
            held: false,
            fingerprint: Some(Utf16Text::from(direct_interrupt_fingerprint(text))),
            insert_before_id: None,
        })
        .expect("enqueue test-owned queue message");
    assert!(
        matches!(&result, EnqueueStoreResult::Inserted { .. }),
        "test queue message should be inserted: {result:?}"
    );
}

async fn wait_for_agent_status(client: &mut ClientWebSocket, agent_id: &str, expected: &str) {
    bounded(async {
        for attempt in 0..100 {
            let request_id = format!("fetch-status-{attempt}");
            send_session_message(
                client,
                json!({
                    "type": "fetch_agent_request",
                    "requestId": request_id.as_str(),
                    "agentId": agent_id,
                }),
            )
            .await;
            for _ in 0..32 {
                let message = receive_session_message(client).await;
                if message.get("type").and_then(Value::as_str) == Some("fetch_agent_response")
                    && message
                        .pointer("/payload/requestId")
                        .and_then(Value::as_str)
                        == Some(request_id.as_str())
                {
                    if message
                        .pointer("/payload/agent/status")
                        .and_then(Value::as_str)
                        == Some(expected)
                    {
                        return;
                    }
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("agent {agent_id} did not reach status {expected}");
    })
    .await;
}

async fn assert_no_permission_prompt_for_agent(client: &mut ClientWebSocket, agent_id: &str) {
    let observed = timeout(Duration::from_millis(250), async {
        loop {
            let root = receive_json(client).await;
            let message_type = root.pointer("/message/type").and_then(Value::as_str);
            let for_agent = root
                .pointer("/message/payload/agentId")
                .and_then(Value::as_str)
                == Some(agent_id);
            let permission_envelope = message_type == Some("agent_permission_request");
            let streamed_permission = message_type == Some("agent_stream")
                && root
                    .pointer("/message/payload/event/type")
                    .and_then(Value::as_str)
                    == Some("permission_requested");
            if for_agent && (permission_envelope || streamed_permission) {
                break root;
            }
        }
    })
    .await;
    if let Ok(message) = observed {
        panic!("unauthorized session received a permission prompt: {message}");
    }
}

async fn assert_no_turn_started_for_agent(
    client: &mut ClientWebSocket,
    agent_id: &str,
    window: Duration,
) {
    let observed = timeout(window, async {
        loop {
            let root = receive_json(client).await;
            let for_agent = root
                .pointer("/message/payload/agentId")
                .and_then(Value::as_str)
                == Some(agent_id);
            let turn_started = root.pointer("/message/type").and_then(Value::as_str)
                == Some("agent_stream")
                && root
                    .pointer("/message/payload/event/type")
                    .and_then(Value::as_str)
                    == Some("turn_started");
            if for_agent && turn_started {
                break root;
            }
        }
    })
    .await;
    if let Ok(message) = observed {
        panic!("queued message started a turn while it was held: {message}");
    }
}

async fn current_mode(client: &mut ClientWebSocket, id: &str) -> Value {
    send_session_message(
        client,
        json!({
            "type":"fetch_agent_request","agentId":id,"requestId":"fetch-mode"
        }),
    )
    .await;
    let fetched = receive_session_type(client, "fetch_agent_response").await;
    fetched["payload"]["agent"]["currentModeId"].clone()
}

#[tokio::test]
async fn send_session_mode_precedes_turn_and_persists() {
    let Some(_) = require_fake_claude("send_session_mode_precedes_turn_and_persists") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let record = workdir.path().join("mode-record");
    let mut create =
        create_agent_message("mode", &workdir.path().to_string_lossy(), "stream", None);
    create["config"]["modeId"] = json!("default");
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "mode", create).await;
    for (request, mode, count) in [("plan", "plan", 1), ("bad", "invalid", 1), ("empty", "", 2)] {
        let mut message = json!({
            "type":"send_agent_message_request","agentId":id,"requestId":request,
            "text":request,"sessionMode":mode
        });
        if !mode.is_empty() {
            message["messageId"] = json!(request);
        }
        send_session_message(&mut client, message).await;
        let response = receive_send_response(&mut client, request).await;
        assert_eq!(
            response["payload"]["accepted"],
            request != "bad",
            "{response}"
        );
        if request == "bad" {
            assert!(
                response["payload"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("Invalid mode"),
                "{response}"
            );
        } else {
            wait_for_recorded_user_frames(&record, count).await;
        }
        wait_for_agent_status(&mut client, &id, "idle").await;
        assert_eq!(current_mode(&mut client, &id).await, "plan");
        assert_eq!(recorded_user_frames(&record).len(), count);
    }
    let frames = recorded_frames(&record);
    let first_user = frames
        .iter()
        .position(|frame| frame["type"] == "user")
        .unwrap();
    assert!(
        frames[..first_user]
            .iter()
            .any(|frame| frame["request"]["subtype"] == "set_permission_mode"
                && frame["request"]["mode"] == "plan")
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn queued_mode_rejection_preserves_the_compatible_batch() {
    let Some(_) = require_fake_claude("queued_mode_rejection_preserves_the_compatible_batch")
    else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let id = create_agent(
        &mut client,
        "mode-failure",
        &workdir.path().to_string_lossy(),
        "permission-plan-retry",
    )
    .await;
    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&database);
    send_session_message(
        &mut client,
        json!({
            "type":"send_agent_message_request","agentId":id,"requestId":"invalid",
            "messageId":"invalid","text":"invalid","activeTurnBehavior":"queue",
            "sessionMode":"invalidMode"
        }),
    )
    .await;
    let rejected = receive_send_response(&mut client, "invalid").await;
    assert_eq!(rejected["payload"]["accepted"], false, "{rejected}");
    assert!(
        rejected["payload"]["error"]
            .as_str()
            .unwrap()
            .contains("invalidMode"),
        "{rejected}"
    );
    assert!(queue.list_by_recipient(&id).unwrap().is_empty());

    seed_interrupt(&home, &id, "first", "plan this", Some("plan"));
    send_session_message(
        &mut client,
        json!({
            "type":"send_agent_message_request","agentId":id,"requestId":"second",
            "messageId":"second","text":"also this","activeTurnBehavior":"queue"
        }),
    )
    .await;
    let response = receive_send_response(&mut client, "second").await;
    assert_eq!(response["payload"]["accepted"], true, "{response}");
    let rows = queue.list_by_recipient(&id).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.lossy()).collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(
        rows.iter()
            .all(|row| row.held && row.state == QueuedMessageState::Queued),
        "{rows:?}"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_message_streams_frames_and_returns_to_idle() {
    let Some(_) = require_fake_claude("send_message_streams_frames_and_returns_to_idle") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(&mut client, "create-stream", &cwd, "stream").await;

    send_prompt(&mut client, "send-stream", &agent_id, "say hello").await;

    let mut saw_response = false;
    let mut saw_timeline = false;
    let mut saw_turn_completed = false;
    let mut saw_idle = false;
    let mut saw_sequence_metadata = false;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-stream")
        {
            assert_eq!(
                message
                    .pointer("/payload/accepted")
                    .and_then(Value::as_bool),
                Some(true),
                "send should be accepted: {message}"
            );
            assert!(
                message
                    .pointer("/payload/error")
                    .is_some_and(Value::is_null)
            );
            saw_response = true;
        }
        if is_stream_event(&message, "timeline") {
            saw_timeline = true;
            saw_sequence_metadata |= message.pointer("/payload/seq").is_some_and(Value::is_u64)
                && message
                    .pointer("/payload/epoch")
                    .is_some_and(Value::is_string);
        }
        saw_turn_completed |= is_stream_event(&message, "turn_completed");
        saw_idle |= is_status(&message, "idle");
        if saw_response && saw_timeline && saw_turn_completed && saw_idle {
            break;
        }
    }

    assert!(saw_response, "missing send_agent_message_response");
    assert!(saw_timeline, "missing streamed timeline item");
    assert!(saw_turn_completed, "missing turn_completed stream event");
    assert!(saw_idle, "agent did not return to idle status");
    assert!(
        saw_sequence_metadata,
        "streamed timeline items should carry authoritative sequence metadata"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_streaming_turn_cancels_turn_and_returns_to_idle() {
    let Some(_) =
        require_fake_claude("cancel_during_streaming_turn_cancels_turn_and_returns_to_idle")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(&mut client, "create-cancel", &cwd, "interrupt").await;

    send_prompt(&mut client, "send-cancel", &agent_id, "hold a turn open").await;
    let mut saw_turn_started = false;
    for _ in 0..32 {
        let message = receive_session_message(&mut client).await;
        saw_turn_started |= is_stream_event(&message, "turn_started");
        if saw_turn_started {
            break;
        }
    }
    assert!(saw_turn_started, "turn did not start before cancel");

    send_session_message(
        &mut client,
        json!({
            "type": "cancel_agent_request",
            "requestId": "cancel-1",
            "agentId": agent_id,
        }),
    )
    .await;

    let mut saw_cancel_response = false;
    let mut saw_turn_canceled = false;
    let mut saw_idle = false;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("cancel-1")
        {
            assert!(
                message
                    .pointer("/payload/agent")
                    .is_some_and(Value::is_object),
                "correlated cancel should return an agent snapshot: {message}"
            );
            saw_cancel_response = true;
        }
        saw_turn_canceled |= is_stream_event(&message, "turn_canceled");
        saw_idle |= is_status(&message, "idle");
        if saw_cancel_response && saw_turn_canceled && saw_idle {
            break;
        }
    }

    assert!(saw_cancel_response, "missing cancel_agent_response");
    assert!(saw_turn_canceled, "missing turn_canceled stream event");
    assert!(saw_idle, "agent did not return to idle after cancellation");

    shutdown_cleanly(handle).await;
}

async fn run_permission_scenario(script: &str, behavior: &str) {
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(&mut client, "create-permission", &cwd, script).await;

    send_prompt(
        &mut client,
        "send-permission",
        &agent_id,
        "run a tool that needs permission",
    )
    .await;

    let mut permission_request_id = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("agent_permission_request") {
            assert_eq!(
                message.pointer("/payload/agentId").and_then(Value::as_str),
                Some(agent_id.as_str())
            );
            assert_eq!(
                message
                    .pointer("/payload/request/name")
                    .and_then(Value::as_str),
                Some("Bash")
            );
            permission_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            break;
        }
    }
    let permission_request_id = permission_request_id
        .expect("permission-requesting turn should emit agent_permission_request");

    let response = if behavior == "allow" {
        json!({"behavior": "allow"})
    } else {
        json!({"behavior": "deny", "message": "denied by test"})
    };
    send_session_message(
        &mut client,
        json!({
            "type": "agent_permission_response",
            "agentId": agent_id,
            "requestId": permission_request_id,
            "response": response,
        }),
    )
    .await;

    let mut saw_resolved = false;
    let mut saw_expected_terminal = false;
    let mut saw_expected_status = false;
    let (terminal_event, terminal_status) = if behavior == "allow" {
        ("turn_completed", "idle")
    } else {
        ("turn_failed", "error")
    };
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("agent_permission_resolved") {
            assert_eq!(
                message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str),
                Some(permission_request_id.as_str())
            );
            assert_eq!(
                message
                    .pointer("/payload/resolution/behavior")
                    .and_then(Value::as_str),
                Some(behavior)
            );
            saw_resolved = true;
        }
        saw_expected_terminal |= is_stream_event(&message, terminal_event);
        saw_expected_status |= is_status(&message, terminal_status);
        if saw_resolved && saw_expected_terminal && saw_expected_status {
            break;
        }
    }

    assert!(saw_resolved, "missing agent_permission_resolved");
    assert!(
        saw_expected_terminal,
        "permission turn did not emit {terminal_event}"
    );
    assert!(
        saw_expected_status,
        "permission turn did not reach {terminal_status} status"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_allow_resolves_request_and_completes_turn() {
    let Some(_) = require_fake_claude("permission_allow_resolves_request_and_completes_turn")
    else {
        return;
    };
    run_permission_scenario("permission-allow", "allow").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_deny_resolves_request_and_fails_turn() {
    let Some(_) = require_fake_claude("permission_deny_resolves_request_and_fails_turn") else {
        return;
    };
    run_permission_scenario("permission-deny", "deny").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_prompt_permission_reaches_creator_without_directory_subscription() {
    let Some(_) = require_fake_claude(
        "initial_prompt_permission_reaches_creator_without_directory_subscription",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();

    send_session_message(
        &mut client,
        create_agent_message(
            "create-initial-permission",
            &cwd,
            "permission-allow",
            Some("run a tool that needs permission"),
        ),
    )
    .await;

    let mut created_agent_id = None;
    let mut permission_message = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        let message_type = message
            .get("type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        match message_type.as_deref() {
            Some("agent.create.response")
                if message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("create-initial-permission") =>
            {
                let payload = message.get("payload").expect("create response payload");
                assert!(
                    payload.get("error").is_some_and(Value::is_null),
                    "create should not fail: {payload}"
                );
                created_agent_id = payload
                    .pointer("/agent/id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            Some("agent_permission_request") => {
                permission_message = Some(message);
            }
            _ => {}
        }
        if created_agent_id.is_some() && permission_message.is_some() {
            break;
        }
    }

    let agent_id = created_agent_id.expect("missing initial-prompt create response");
    let permission = permission_message
        .expect("initial-prompt permission did not reach the unsubscribed creator");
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

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_write_only_session_does_not_receive_other_agent_permission_requests() {
    let Some(_) = require_fake_claude(
        "workspace_write_only_session_does_not_receive_other_agent_permission_requests",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let mut writer =
        connect_with_session_permissions(handle.local_addr(), json!(["workspace.write"])).await;
    let _writer_agent_id = create_agent(&mut writer, "create-write-only", &cwd, "stream").await;

    let mut creator = connect_with_hello(handle.local_addr()).await;
    let agent_id = create_agent(
        &mut creator,
        "create-permission-audience",
        &cwd,
        "permission-allow",
    )
    .await;
    send_prompt(
        &mut writer,
        "send-permission-audience",
        &agent_id,
        "run a tool that needs permission",
    )
    .await;

    let permission = receive_session_type(&mut creator, "agent_permission_request").await;
    assert_eq!(
        permission
            .pointer("/payload/agentId")
            .and_then(Value::as_str),
        Some(agent_id.as_str())
    );
    assert_no_permission_prompt_for_agent(&mut writer, &agent_id).await;

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsubscribed_creator_receives_permission_resolution_answered_by_another_connection() {
    let Some(_) = require_fake_claude(
        "unsubscribed_creator_receives_permission_resolution_answered_by_another_connection",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut creator = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();

    send_session_message(
        &mut creator,
        create_agent_message(
            "create-resolution-audience",
            &cwd,
            "permission-allow",
            Some("run a tool that needs permission"),
        ),
    )
    .await;

    let mut created_agent_id = None;
    let mut permission_request_id = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut creator).await;
        match message.get("type").and_then(Value::as_str) {
            Some("agent.create.response")
                if message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("create-resolution-audience") =>
            {
                created_agent_id = message
                    .pointer("/payload/agent/id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            Some("agent_permission_request") => {
                permission_request_id = message
                    .pointer("/payload/request/id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            _ => {}
        }
        if created_agent_id.is_some() && permission_request_id.is_some() {
            break;
        }
    }
    let agent_id = created_agent_id.expect("missing create response");
    let permission_request_id = permission_request_id.expect("missing permission request");

    let mut answerer = connect_with_hello(handle.local_addr()).await;
    send_session_message(
        &mut answerer,
        json!({
            "type": "agent_permission_response",
            "agentId": agent_id.as_str(),
            "requestId": permission_request_id.as_str(),
            "response": {"behavior": "allow"},
        }),
    )
    .await;

    let resolved = receive_session_type(&mut creator, "agent_permission_resolved").await;
    assert_eq!(
        resolved
            .pointer("/payload/requestId")
            .and_then(Value::as_str),
        Some(permission_request_id.as_str())
    );
    assert_eq!(
        resolved
            .pointer("/payload/resolution/behavior")
            .and_then(Value::as_str),
        Some("allow")
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_finish_includes_a_queue_restored_at_startup() {
    let Some(_) = require_fake_claude("wait_for_finish_includes_a_queue_restored_at_startup")
    else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy();
    let record_dir = workdir.path().join("fake-claude-record");
    // Give the first client time to issue its wait while the new session is still loading.
    let mut create = create_agent_message("create", &cwd, "initialize-delayed", None);
    create["env"]["PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS"] = json!("250");
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record_dir);
    create["env"]["PASEO_FAKE_CLAUDE_REPLY"] = json!("finished after restart");
    let agent_id = create_agent_with_message(&mut client, "create", create).await;
    let previous = QueueWatch::connect(&handle, &workdir, &agent_id)
        .await
        .cursor;
    drop(client);
    shutdown_cleanly(handle).await;

    // Simulate shutdown between admission and dispatch. No client retries the send.
    let prompt = "queued before restart";
    enqueue_interrupt_owned_message(&home, &agent_id, "restart-message", prompt);
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    send_session_message(
        &mut client,
        json!({
            "type": "wait_for_finish_request",
            "requestId": "wait-restored",
            "agentId": agent_id,
            "timeoutMs": 4000,
        }),
    )
    .await;
    let waited = receive_session_type(&mut client, "wait_for_finish_response").await;
    let payload = &waited["payload"];
    assert_eq!(payload["requestId"], "wait-restored");
    assert_eq!(payload["status"], "idle", "{waited}");
    assert_eq!(payload["lastMessage"], "finished after restart", "{waited}");
    assert_eq!(recorded_user_prompts(&record_dir, prompt), 1);

    send_session_message(
        &mut client,
        json!({
            "type":"agent.queue.sync.request", "requestId":"restored", "args":{"agentId":agent_id},
            "sync":previous
        }),
    )
    .await;
    let restored = receive_session_type(&mut client, "agent.queue.sync.response").await;
    assert_eq!(restored["payload"]["sync"]["reason"], "epoch_changed");
    assert_eq!(
        restored["payload"]["snapshot"],
        json!({"items":[],"meta":{"held":false}})
    );

    drop(client);
    shutdown_cleanly(handle).await;
    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA])
        .expect("open restored queue");
    assert!(
        create_sqlite_agent_message_queue_store(&database)
            .list_by_recipient(&agent_id)
            .expect("read restored queue")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_command_dispatches_after_the_plain_prompt() {
    let Some(_) = require_fake_claude("queued_command_dispatches_after_the_plain_prompt") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let record = workdir.path().join("command-record");
    let mut create = create_agent_message(
        "command",
        &workdir.path().to_string_lossy(),
        "permission-allow",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "command", create).await;
    send_prompt(&mut client, "start", &id, "hold").await;
    let mut permission = receive_session_type(&mut client, "agent_permission_request").await;
    let prompts = [("plain", "finish this"), ("compact", "/compact")];
    for (request, text) in prompts {
        send_session_message(
            &mut client,
            json!({
                "type":"send_agent_message_request","agentId":id,"requestId":request,
                "messageId":request,"text":text,"activeTurnBehavior":"queue"
            }),
        )
        .await;
        let response = receive_send_response(&mut client, request).await;
        assert_eq!(
            response["payload"]["deliveryStatus"], "queued",
            "{response}"
        );
    }
    for (index, (_, text)) in prompts.into_iter().enumerate() {
        send_session_message(
            &mut client,
            json!({
                "type":"agent_permission_response","agentId":id,
                "requestId":permission["payload"]["request"]["id"],
                "response":{"behavior":"allow"}
            }),
        )
        .await;
        permission = receive_session_type(&mut client, "agent_permission_request").await;
        let frames = recorded_user_frames(&record);
        assert_eq!(frames.len(), index + 2, "{frames:?}");
        let content = &frames[index + 1]["message"]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1, "{content}");
        assert_eq!(content[0]["text"], text);
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_follow_up_dispatches_before_terminal_idle_signal() {
    let Some(_) = require_fake_claude("queued_follow_up_dispatches_before_terminal_idle_signal")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(
        &mut client,
        "create-queued-follow-up",
        &cwd,
        "permission-allow",
    )
    .await;

    send_prompt(
        &mut client,
        "send-queued-follow-up-initial",
        &agent_id,
        "run a tool that needs permission",
    )
    .await;
    let mut initial_accepted = false;
    let mut permission_request_id = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-queued-follow-up-initial")
        {
            initial_accepted = message
                .pointer("/payload/accepted")
                .and_then(Value::as_bool)
                == Some(true);
        }
        if message.get("type").and_then(Value::as_str) == Some("agent_permission_request") {
            permission_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if initial_accepted && permission_request_id.is_some() {
            break;
        }
    }
    assert!(initial_accepted, "initial send should be accepted");
    let permission_request_id = permission_request_id.expect("missing permission request");

    let original_mode = current_mode(&mut client, &agent_id).await;
    assert_ne!(original_mode, "plan");
    send_session_message(
        &mut client,
        json!({
            "type":"send_agent_message_request","agentId":agent_id,
            "requestId":"send-queued-follow-up","messageId":"plain-queued-follow-up",
            "text":"finish the queued follow-up","activeTurnBehavior":"queue","sessionMode":"plan"
        }),
    )
    .await;
    let queued = receive_send_response(&mut client, "send-queued-follow-up").await;
    assert_eq!(
        queued.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "queued follow-up should be accepted: {queued}"
    );
    assert_eq!(
        queued
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "follow-up should remain queued while the first turn runs: {queued}"
    );

    assert_eq!(current_mode(&mut client, &agent_id).await, original_mode);
    send_session_message(
        &mut client,
        json!({
            "type": "agent_permission_response",
            "agentId": agent_id.as_str(),
            "requestId": permission_request_id.as_str(),
            "response": {"behavior": "allow"},
        }),
    )
    .await;

    let mut saw_initial_terminal = false;
    let mut saw_followup_started = false;
    let mut allowed_followup_permission = false;
    let mut saw_followup_completed = false;
    let mut saw_final_idle = false;
    for _ in 0..128 {
        let message = receive_session_message(&mut client).await;
        if saw_initial_terminal && !saw_followup_completed {
            assert!(
                !is_status(&message, "idle"),
                "daemon reported idle while the queued follow-up was still pending: {message}"
            );
        }
        if !saw_initial_terminal && is_stream_event(&message, "turn_completed") {
            saw_initial_terminal = true;
            continue;
        }
        saw_followup_started |= saw_initial_terminal && is_stream_event(&message, "turn_started");
        if saw_initial_terminal
            && !allowed_followup_permission
            && message.get("type").and_then(Value::as_str) == Some("agent_permission_request")
        {
            allowed_followup_permission = true;
            let followup_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .expect("follow-up permission request id")
                .to_owned();
            send_session_message(
                &mut client,
                json!({
                    "type": "agent_permission_response",
                    "agentId": agent_id.as_str(),
                    "requestId": followup_request_id.as_str(),
                    "response": {"behavior": "allow"},
                }),
            )
            .await;
        }
        saw_followup_completed |=
            saw_followup_started && is_stream_event(&message, "turn_completed");
        if saw_followup_completed && is_status(&message, "idle") {
            saw_final_idle = true;
            break;
        }
    }

    assert!(saw_initial_terminal, "missing initial turn completion");
    assert!(saw_followup_started, "queued follow-up turn did not start");
    assert!(
        allowed_followup_permission,
        "queued follow-up did not request permission"
    );
    assert!(
        saw_followup_completed,
        "queued follow-up turn did not complete"
    );
    assert!(
        saw_final_idle,
        "agent did not become idle after the queued follow-up completed"
    );

    assert_eq!(current_mode(&mut client, &agent_id).await, "plan");
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recoverable_turn_failure_keeps_running_while_queued_successor_is_pending() {
    let Some(_) = require_fake_claude(
        "recoverable_turn_failure_keeps_running_while_queued_successor_is_pending",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(
        &mut client,
        "create-failed-turn-successor",
        &cwd,
        "permission-deny",
    )
    .await;

    send_prompt(
        &mut client,
        "send-failed-turn-initial",
        &agent_id,
        "run a tool that needs permission",
    )
    .await;
    let mut initial_accepted = false;
    let mut permission_request_id = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-failed-turn-initial")
        {
            initial_accepted = message
                .pointer("/payload/accepted")
                .and_then(Value::as_bool)
                == Some(true);
        }
        if message.get("type").and_then(Value::as_str) == Some("agent_permission_request") {
            permission_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if initial_accepted && permission_request_id.is_some() {
            break;
        }
    }
    assert!(initial_accepted, "initial send should be accepted");
    let permission_request_id = permission_request_id.expect("missing permission request");

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-failed-turn-successor",
        &agent_id,
        "continue after the failed turn",
        Some("failed-turn-successor"),
        Some("queue"),
    )
    .await;
    let queued = receive_send_response(&mut client, "send-failed-turn-successor").await;
    assert_eq!(
        queued.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "queued successor should be accepted: {queued}"
    );
    assert_eq!(
        queued
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "successor should remain queued while the failing turn runs: {queued}"
    );

    send_session_message(
        &mut client,
        json!({
            "type": "agent_permission_response",
            "agentId": agent_id.as_str(),
            "requestId": permission_request_id.as_str(),
            "response": {"behavior": "deny", "message": "denied by test"},
        }),
    )
    .await;

    let mut saw_initial_failed = false;
    let mut status_after_failure = None;
    let mut saw_successor_started = false;
    let mut denied_successor_permission = false;
    let mut saw_successor_failed = false;
    let mut saw_final_error = false;
    for _ in 0..128 {
        let message = receive_session_message(&mut client).await;
        if saw_initial_failed && !saw_successor_failed {
            assert!(
                !is_status(&message, "error"),
                "daemon reported error while the dispatched queued successor was pending: {message}"
            );
        }
        if !saw_initial_failed && is_stream_event(&message, "turn_failed") {
            saw_initial_failed = true;
            continue;
        }
        if saw_initial_failed
            && status_after_failure.is_none()
            && message.get("type").and_then(Value::as_str) == Some("agent_status")
        {
            status_after_failure = Some(message.clone());
        }
        saw_successor_started |= saw_initial_failed && is_stream_event(&message, "turn_started");
        if saw_successor_started
            && !denied_successor_permission
            && message.get("type").and_then(Value::as_str) == Some("agent_permission_request")
        {
            denied_successor_permission = true;
            let successor_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .expect("successor permission request id")
                .to_owned();
            send_session_message(
                &mut client,
                json!({
                    "type": "agent_permission_response",
                    "agentId": agent_id.as_str(),
                    "requestId": successor_request_id.as_str(),
                    "response": {"behavior": "deny", "message": "denied by test"},
                }),
            )
            .await;
        }
        saw_successor_failed |= saw_successor_started && is_stream_event(&message, "turn_failed");
        if saw_successor_failed && is_status(&message, "error") {
            saw_final_error = true;
            break;
        }
    }

    assert!(saw_initial_failed, "missing failed turn event");
    let status_after_failure =
        status_after_failure.expect("missing agent status after the failed turn");
    assert!(
        is_status(&status_after_failure, "running"),
        "failed turn with a dispatched successor should keep the agent running: {status_after_failure}"
    );
    assert!(
        status_after_failure
            .pointer("/payload/info/lastError")
            .and_then(Value::as_str)
            .is_some_and(|error| !error.is_empty()),
        "failed turn should still record its error diagnostic: {status_after_failure}"
    );
    assert!(saw_successor_started, "queued successor turn did not start");
    assert!(
        denied_successor_permission,
        "queued successor did not request permission"
    );
    assert!(saw_successor_failed, "queued successor turn did not fail");
    assert!(
        saw_final_error,
        "agent did not report error after the queued successor itself failed"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_queued_successor_keeps_lifecycle_running_until_own_terminal() {
    let Some(_) =
        require_fake_claude("fast_queued_successor_keeps_lifecycle_running_until_own_terminal")
    else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");
    let interrupt_text = "fast interrupt trigger";
    let queued_text = "fast queued successor";

    initialize_agent_database(&home);
    let mut create_message =
        create_agent_message("create-fast-queued-successor", &cwd, "interrupt", None);
    let env = create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env");
    env.insert(
        "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
        Value::String(record_dir.to_string_lossy().into_owned()),
    );
    env.insert(
        "PASEO_FAKE_CLAUDE_PARTIAL".to_owned(),
        Value::String("0".to_owned()),
    );
    let agent_id =
        create_agent_with_message(&mut client, "create-fast-queued-successor", create_message)
            .await;

    send_prompt(
        &mut client,
        "send-fast-successor-initial",
        &agent_id,
        "hold a turn open",
    )
    .await;
    let initial = receive_send_response(&mut client, "send-fast-successor-initial").await;
    assert_eq!(
        initial
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "initial send should be accepted: {initial}"
    );
    wait_for_recorded_user_frames(&record_dir, 1).await;

    enqueue_interrupt_owned_message(
        &home,
        &agent_id,
        "fast-interrupt-trigger-message",
        interrupt_text,
    );
    send_session_message(
        &mut client,
        json!({
            "type": "send_agent_message_request",
            "requestId": "send-fast-queued-successor",
            "agentId": agent_id.as_str(),
            "text": queued_text,
            "messageId": "fast-queued-successor-message",
            "activeTurnBehavior": "queue",
        }),
    )
    .await;
    let mut queued_response = None;
    let mut successful_completions = 0_u32;
    let mut saw_initial_canceled = false;
    let mut successor_starts = 0_u32;
    let mut saw_final_idle = false;
    for _ in 0..192 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-fast-queued-successor")
        {
            queued_response = Some(message.clone());
        }
        saw_initial_canceled |= is_stream_event(&message, "turn_canceled");
        if saw_initial_canceled && is_stream_event(&message, "turn_started") {
            successor_starts += 1;
        }
        if is_stream_event(&message, "turn_completed") {
            successful_completions += 1;
        }
        if saw_initial_canceled && successful_completions < 2 {
            assert!(
                !is_status(&message, "idle"),
                "daemon reported idle while a fast queued successor was still buffered: {message}"
            );
        }
        saw_final_idle |= successful_completions == 2 && is_status(&message, "idle");
        if queued_response.is_some()
            && saw_initial_canceled
            && successor_starts == 2
            && successful_completions == 2
            && saw_final_idle
        {
            break;
        }
    }

    let queued = queued_response.expect("missing queued successor send response");
    assert_eq!(
        queued.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "queued successor should be accepted: {queued}"
    );
    assert_eq!(
        queued
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "successor should be admitted through the queue: {queued}"
    );
    assert_eq!(
        queued
            .pointer("/payload/activeTurnBehavior")
            .and_then(Value::as_str),
        Some("queue"),
        "successor should keep ordinary queue behavior: {queued}"
    );
    assert!(saw_initial_canceled, "missing initial turn cancellation");
    assert_eq!(
        successor_starts, 2,
        "interrupt trigger and queued successor turns should both start"
    );
    assert_eq!(
        successful_completions, 2,
        "interrupt trigger and queued successor turns should both complete"
    );
    assert!(
        saw_final_idle,
        "agent did not become idle after the fast queued successor completed"
    );
    assert_eq!(
        recorded_user_prompts(&record_dir, interrupt_text),
        1,
        "interrupt trigger should reach the fake CLI exactly once"
    );
    assert_eq!(
        recorded_user_prompts(&record_dir, queued_text),
        1,
        "fast queued successor should reach the fake CLI exactly once"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_queued_result_only_successor_dispatches_next_before_idle() {
    let Some(_) =
        require_fake_claude("fast_queued_result_only_successor_dispatches_next_before_idle")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(
        &mut client,
        "create-result-only-successor",
        &cwd,
        "result-only-successor",
    )
    .await;

    send_prompt(
        &mut client,
        "send-result-only-initial",
        &agent_id,
        "hold a turn open",
    )
    .await;
    let initial = receive_send_response(&mut client, "send-result-only-initial").await;
    assert_eq!(
        initial
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "initial send should be accepted: {initial}"
    );
    let permission = receive_session_type(&mut client, "agent_permission_request").await;
    let permission_request_id = permission
        .pointer("/payload/request/id")
        .and_then(Value::as_str)
        .expect("initial permission request id")
        .to_owned();

    for (request_id, message_id, text, mode) in [
        (
            "send-result-only-first",
            "result-only-first",
            "first queued follow-up",
            None,
        ),
        (
            "send-result-only-second",
            "result-only-second",
            "second queued follow-up",
            Some("plan"),
        ),
    ] {
        let mut message = json!({
            "type":"send_agent_message_request",
            "agentId":agent_id.as_str(),
            "requestId":request_id,
            "messageId":message_id,
            "text":text,
            "activeTurnBehavior":"queue",
        });
        if let Some(mode) = mode {
            message["sessionMode"] = Value::String(mode.to_owned());
        }
        send_session_message(&mut client, message).await;
        let response = receive_send_response(&mut client, request_id).await;
        assert_eq!(
            response
                .pointer("/payload/accepted")
                .and_then(Value::as_bool),
            Some(true),
            "queued send should be accepted: {response}"
        );
        assert_eq!(
            response
                .pointer("/payload/deliveryStatus")
                .and_then(Value::as_str),
            Some("queued"),
            "follow-up should wait in the queue: {response}"
        );
    }

    send_session_message(
        &mut client,
        json!({
            "type":"agent_permission_response",
            "agentId":agent_id.as_str(),
            "requestId":permission_request_id.as_str(),
            "response":{"behavior":"allow"},
        }),
    )
    .await;

    let mut completed_turns = 0_u32;
    let mut next_started = false;
    let mut saw_final_idle = false;
    for _ in 0..192 {
        let message = receive_session_message(&mut client).await;
        if is_stream_event(&message, "turn_completed") {
            completed_turns += 1;
        }
        if completed_turns >= 2 && is_stream_event(&message, "turn_started") {
            next_started = true;
        }
        if completed_turns >= 2 && !next_started {
            assert!(
                !is_status(&message, "idle"),
                "daemon reported idle before the next queued follow-up started: {message}"
            );
        }
        if next_started && completed_turns >= 3 && is_status(&message, "idle") {
            saw_final_idle = true;
            break;
        }
    }

    assert_eq!(
        completed_turns, 3,
        "initial turn, result-only follow-up and next follow-up should complete"
    );
    assert!(
        next_started,
        "the next queued follow-up did not start after the result-only one"
    );
    assert!(
        saw_final_idle,
        "agent did not become idle after the last queued follow-up completed"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_restores_held_senders_and_provider_switch() {
    let Some(_) = require_fake_claude("queue_restores_held_senders_and_provider_switch") else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let id = create_agent(
        &mut client,
        "new",
        &workdir.path().to_string_lossy(),
        "interrupt",
    )
    .await;
    drop(client);
    shutdown_cleanly(handle).await;

    let switch = json!({"provider":"claude","model":null,"modeId":"plan","thinkingOptionId":null});
    let sources = [
        json!({"kind":"agent-message","agentId":"sender","serverId":"other","title":"Worker"}),
        json!({"kind":"agent-notification","agentId":"worker","event":"permission-required"}),
        json!({"kind":"change-request-update","url":"https://example.org/pull/7"}),
    ];
    {
        let db = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
        let queue = create_sqlite_agent_message_queue_store(&db);
        for (index, source) in sources.iter().enumerate() {
            queue
                .enqueue(&EnqueueStoreInput {
                    author: None,
                    id: Utf16Text::from(format!("m{index}")),
                    recipient_id: id.clone(),
                    enqueued_at: "2026-01-01T00:00:00.000Z".into(),
                    text: Utf16Text::from("held"),
                    attachments: vec![],
                    source: Some(paseo_core::LosslessJson::from_value(source.clone())),
                    session_mode: None,
                    provider_switch: Some(paseo_core::LosslessJson::from_value(switch.clone())),
                    unarchive: false,
                    clear_pending_permissions: false,
                    urgency: None,
                    held: true,
                    fingerprint: None,
                    insert_before_id: None,
                })
                .unwrap();
        }
    }

    let handle = start_test_daemon(&home).await;
    let mut legacy = connect_with_hello(handle.local_addr()).await;
    send_session_message(
        &mut legacy,
        json!({
            "type":"agent.queue.sync.request","requestId":"list","args":{"agentId":id},
            "subscribe":{"subscriptionId":"legacy"}
        }),
    )
    .await;
    let response = receive_session_type(&mut legacy, "agent.queue.sync.response").await;
    let payload = &response["payload"];
    assert_eq!(payload["subscriptionId"], "legacy");
    assert_eq!(payload["sync"]["headSeq"], 4);
    assert_eq!(payload["snapshot"]["meta"]["held"], true);
    for (index, mut source) in sources.into_iter().enumerate() {
        let value = &payload["snapshot"]["items"][index]["value"];
        source["kind"] = json!(source["kind"].as_str().unwrap().replace('-', "_"));
        assert_eq!(value["sender"], source);
        assert_eq!(value["providerSwitch"], switch);
        assert!(value.get("attachments").is_none());
    }
    send_session_message(
        &mut legacy,
        json!({
            "type":"agent.queue.withdraw.request","requestId":"edit","agentId":id,"messageId":"m0"
        }),
    )
    .await;
    let update = receive_session_type(&mut legacy, "agent.queue.update").await;
    assert!(update["payload"].get("subscriptionId").is_none());
    let response = receive_session_type(&mut legacy, "agent.queue.withdraw.response").await;
    assert_eq!(
        response["payload"]["item"],
        payload["snapshot"]["items"][0]["value"]
    );
    shutdown_cleanly(handle).await;
}

struct QueueWatch {
    client: DaemonClient,
    subscription_id: String,
    cursor: SyncCursor,
}

impl QueueWatch {
    async fn connect(handle: &DaemonHandle, workdir: &TempDir, agent_id: &str) -> Self {
        let mut client = DaemonClient::connect(
            &handle.local_addr().to_string(),
            &workdir.path().join("observer"),
            TEST_TIMEOUT,
            &ClientIdentity::new(ClientType::Browser, "desktop", "0.20.3", "client-id"),
        )
        .await
        .unwrap();
        assert!(client.supports_agent_message_queue());
        let response = client.agent_queue_sync(agent_id, true, None).await.unwrap();
        assert!(response.error.is_null(), "{response:?}");
        let sync = response.sync.unwrap();
        assert_eq!(sync.mode, SyncMode::Snapshot);
        assert_eq!(sync.reason, Some(SyncReason::NoCursor));
        let snapshot = response.snapshot.unwrap();
        assert!(snapshot.items.is_empty());
        assert!(!snapshot.meta.held);
        Self {
            client,
            subscription_id: response.subscription_id.unwrap(),
            cursor: SyncCursor {
                epoch: sync.epoch,
                after_seq: sync.head_seq,
            },
        }
    }

    async fn next_delta(&mut self) -> AgentQueueDelta {
        bounded(async {
            loop {
                if let SessionOutboundMessage::AgentQueueUpdate { payload } =
                    self.client.next_session_message().await.unwrap()
                {
                    assert_eq!(
                        payload.subscription_id.as_ref(),
                        Some(&self.subscription_id)
                    );
                    assert_eq!(payload.epoch, self.cursor.epoch);
                    assert_eq!(payload.prev_seq, self.cursor.after_seq);
                    assert!(payload.seq > payload.prev_seq);
                    self.cursor.after_seq = payload.seq;
                    return payload.event;
                }
            }
        })
        .await
    }
}

async fn create_queue_recipient(
    handle: &DaemonHandle,
    workdir: &TempDir,
    script: &str,
) -> (ClientWebSocket, String, PathBuf) {
    let mut hello = hello_message(None);
    hello["capabilities"] = json!({"owned_subscriptions":true, "agent_active_turn_behaviors":true});
    let mut client = connect_with_hello_message(handle.local_addr(), hello).await;
    let record = workdir.path().join("queue-record");
    let mut create =
        create_agent_message("create", &workdir.path().to_string_lossy(), script, None);
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create", create).await;
    (client, id, record)
}

async fn start_queue_turn(
    handle: &DaemonHandle,
    workdir: &TempDir,
    script: &str,
) -> (ClientWebSocket, String, PathBuf) {
    let (mut client, id, record) = create_queue_recipient(handle, workdir, script).await;
    send_prompt(&mut client, "start", &id, "hold this turn").await;
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "running").await;
    (client, id, record)
}

async fn queue_peer(client: &mut ClientWebSocket, id: &str, message: &str) {
    send_session_message(client, json!({
        "type":"send_agent_message_request", "agentId":id, "requestId":message,
        "messageId":message, "sourceAgentId":"peer", "text":message, "activeTurnBehavior":"queue"
    })).await;
    let response = receive_send_response(client, message).await;
    assert_eq!(
        response["payload"]["deliveryStatus"], "queued",
        "{response}"
    );
    assert_eq!(response["payload"]["messageId"], message);
}

#[tokio::test]
async fn peer_burst_extends_quiet_window_and_dispatches_as_one_turn() {
    let (_home, workdir, handle) = start_fake_daemon().await;
    let (mut client, id, record) = create_queue_recipient(&handle, &workdir, "stream").await;
    let mut watch = QueueWatch::connect(&handle, &workdir, &id).await;
    queue_peer(&mut client, &id, "first").await;
    assert_eq!(watch.next_delta().await.upserts[0].value.id, "first");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = tokio::time::Instant::now();
    queue_peer(&mut client, &id, "second").await;
    assert_eq!(watch.next_delta().await.upserts[0].value.id, "second");
    assert!(recorded_user_frames(&record).is_empty());
    let dispatch = watch.next_delta().await;
    assert!(second.elapsed() >= Duration::from_secs(2));
    assert_eq!(dispatch.upserts.len(), 2);
    assert!(
        dispatch
            .upserts
            .iter()
            .all(|r| r.value.state == QueueState::Dispatching)
    );
    assert_eq!(watch.next_delta().await.removals.len(), 2);
    wait_for_agent_status(&mut client, &id, "idle").await;
    let frames = recorded_user_frames(&record);
    assert_eq!(frames.len(), 1, "{frames:?}");
    let text = frames[0]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("first\n\n<paseo-message "), "{text}");
    assert!(text.contains("\n\nsecond\n\n<paseo-message "), "{text}");
    assert_eq!(text.matches("<paseo-message ").count(), 2);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn direct_human_bypasses_peers_and_queued_human_flushes_them_in_order() {
    let (_home, workdir, handle) = start_fake_daemon().await;
    handle
        .set_peer_window_for_tests(Duration::from_secs(15), Duration::from_secs(30))
        .await;
    let (mut client, id, record) = create_queue_recipient(&handle, &workdir, "stream").await;
    queue_peer(&mut client, &id, "pending").await;
    send_prompt(&mut client, "direct", &id, "human now").await;
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    assert_eq!(recorded_user_prompts(&record, "human now"), 1);
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "human",
        &id,
        "human queued",
        None,
        Some("queue"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    let frames = recorded_user_frames(&record);
    assert_eq!(frames.len(), 2);
    let text = frames[1]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("pending\n\n<paseo-message "), "{text}");
    assert!(
        text.contains("\n\nhuman queued\n\n<paseo-message kind=\"user-message\" message-id=\"")
            && text.ends_with(" length=\"12\"/>"),
        "{text}"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn withdrawal_and_promotion_during_collection_send_only_the_remaining_peer() {
    let (_home, workdir, handle) = start_fake_daemon().await;
    handle
        .set_peer_window_for_tests(Duration::from_secs(15), Duration::from_secs(30))
        .await;
    let (mut client, id, record) = create_queue_recipient(&handle, &workdir, "stream").await;
    let mut watch = QueueWatch::connect(&handle, &workdir, &id).await;
    queue_peer(&mut client, &id, "keep").await;
    queue_peer(&mut client, &id, "withdraw").await;
    let removed = watch
        .client
        .agent_queue_withdraw(&id, "withdraw")
        .await
        .unwrap();
    assert!(removed.withdrawn, "{removed:?}");
    let promoted = watch
        .client
        .agent_queue_promote(&id, "keep", ActiveTurnBehavior::Steer)
        .await
        .unwrap();
    assert!(promoted.promoted, "{promoted:?}");
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    let frames = recorded_user_frames(&record);
    assert_eq!(frames.len(), 1);
    let text = frames[0]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("keep\n\n<paseo-message "), "{text}");
    assert!(!text.contains("withdraw"), "{text}");
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn shutdown_preserves_a_collecting_batch_for_restart() {
    let (home, workdir, handle) = start_fake_daemon().await;
    handle
        .set_peer_window_for_tests(Duration::from_secs(15), Duration::from_secs(30))
        .await;
    let (mut client, id, record) = create_queue_recipient(&handle, &workdir, "stream").await;
    queue_peer(&mut client, &id, "before-restart").await;
    queue_peer(&mut client, &id, "also-pending").await;
    drop(client);
    shutdown_cleanly(handle).await;
    assert!(recorded_user_frames(&record).is_empty());

    let handle = start_test_daemon(&home).await;
    wait_for_recorded_user_frames(&record, 1).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    let frames = recorded_user_frames(&record);
    assert_eq!(frames.len(), 1);
    let text = frames[0]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("before-restart\n\n<paseo-message "),
        "{text}"
    );
    assert!(
        text.contains("\n\nalso-pending\n\n<paseo-message "),
        "{text}"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn continuous_peer_stream_releases_at_the_window_cap() {
    let (_home, workdir, handle) = start_fake_daemon().await;
    let maximum = Duration::from_millis(1800);
    handle
        .set_peer_window_for_tests(Duration::from_millis(900), maximum)
        .await;
    let (mut client, id, record) = create_queue_recipient(&handle, &workdir, "stream").await;
    let start = tokio::time::Instant::now();
    queue_peer(&mut client, &id, "start").await;
    let admitted = tokio::time::Instant::now();
    timeout(maximum + Duration::from_millis(650), async {
        for index in 1.. {
            if timeout(
                Duration::from_millis(200),
                wait_for_recorded_user_frames(&record, 1),
            )
            .await
            .is_ok()
            {
                break;
            }
            queue_peer(&mut client, &id, &format!("more-{index}")).await;
        }
    })
    .await
    .expect("continuous arrivals kept the window open past its cap");
    assert!(start.elapsed() >= maximum, "stream released before its cap");
    let frames = recorded_user_frames(&record);
    assert_eq!(frames.len(), 1, "{frames:?}");
    let text = frames[0]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("start\n\n<paseo-message "), "{text}");
    assert!(text.contains("more-3\n\n<paseo-message "), "{text}");
    eprintln!(
        "continuous peer batch reached Claude after {:?}",
        admitted.elapsed()
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_sync_and_withdraw_across_connections() {
    let Some(_) = require_fake_claude("queue_sync_and_withdraw_across_connections") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let (mut a, id, record) = start_queue_turn(&handle, &workdir, "interrupt").await;
    let mut b = QueueWatch::connect(&handle, &workdir, &id).await;
    let attachments =
        json!([{"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"old"}]);
    send_session_message(&mut a, json!({
        "type":"send_agent_message_request", "requestId":"enqueue", "agentId":id,
        "messageId":"edit", "text":"edit me", "attachments":attachments, "activeTurnBehavior":"queue"
    })).await;
    let ack = receive_send_response(&mut a, "enqueue").await;
    assert_eq!(ack["payload"]["deliveryStatus"], "queued", "{ack}");
    let added = b.next_delta().await;
    assert_eq!(added.upserts.len(), 1);
    let entry = &added.upserts[0];
    assert_eq!(entry.seq, b.cursor.after_seq);
    assert_eq!(entry.value.id, "edit");
    assert_eq!(entry.value.text, "edit me");
    assert_eq!(entry.value.sender, QueuedMessageSender::User);
    assert_eq!(entry.value.state, QueueState::Queued);
    assert_eq!(json!(entry.value.attachments), attachments);

    // A subscribes after the send, so its snapshot must agree with B's push.
    send_session_message(&mut a, json!({
        "type":"agent.queue.sync.request", "requestId":"watch", "args":{"agentId":id}, "subscribe":{}
    })).await;
    let snapshot = receive_session_type(&mut a, "agent.queue.sync.response").await;
    let watch = &snapshot["payload"];
    assert_eq!(watch["snapshot"]["items"], json!([entry]));
    assert_eq!(watch["sync"]["headSeq"], b.cursor.after_seq);
    assert!(watch["subscriptionId"].is_string());
    assert_ne!(watch["subscriptionId"], b.subscription_id);

    // A modern source cannot replace the host-assigned owner with its own id.
    send_session_message(
        &mut a,
        json!({
            "type":"agent.queue.sync.request", "requestId":"invalid", "args":{"agentId":id},
            "subscribe":{"subscriptionId":"chosen"}
        }),
    )
    .await;
    let rejected = receive_session_type(&mut a, "agent.queue.sync.response").await;
    assert_eq!(
        rejected["payload"]["error"],
        "Subscription IDs are assigned by the host"
    );
    assert!(rejected["payload"].get("snapshot").is_none());

    let cursor = b.cursor.clone();
    let future = SyncCursor {
        epoch: cursor.epoch.clone(),
        after_seq: cursor.after_seq + 1,
    };
    let expired = b
        .client
        .agent_queue_sync(&id, false, Some(future))
        .await
        .unwrap();
    assert_eq!(
        expired.sync.unwrap().reason,
        Some(SyncReason::CursorExpired)
    );
    assert_eq!(expired.snapshot.unwrap().items, added.upserts);

    let withdrawn = b.client.agent_queue_withdraw(&id, "edit").await.unwrap();
    assert!(
        withdrawn.withdrawn && withdrawn.error.is_null(),
        "{withdrawn:?}"
    );
    assert_eq!(withdrawn.item.as_value(), Some(&entry.value));
    let removal = receive_session_type(&mut a, "agent.queue.update").await;
    let push = &removal["payload"];
    assert_eq!(push["subscriptionId"], watch["subscriptionId"]);
    assert_eq!(push["prevSeq"], cursor.after_seq);
    assert_eq!(push["epoch"], cursor.epoch);
    let removed = b.next_delta().await;
    assert_eq!(removed.removals[0].id, "edit");
    assert_eq!(push["event"], json!(removed));
    assert_eq!(push["seq"], b.cursor.after_seq);

    let changes = b
        .client
        .agent_queue_sync(&id, false, Some(cursor))
        .await
        .unwrap();
    assert_eq!(changes.sync.unwrap().mode, SyncMode::Changes);
    assert_eq!(changes.delta.unwrap().removals, removed.removals);
    let miss = b.client.agent_queue_withdraw(&id, "edit").await.unwrap();
    assert!(!miss.withdrawn && miss.error.is_null());
    assert_eq!(
        miss.reason.as_value(),
        Some(&AgentQueueMissReason::NotFound)
    );
    assert_eq!(recorded_user_frames(&record).len(), 1);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_promote_dispatches_and_removes_while_turn_is_running() {
    let Some(_) = require_fake_claude("queue_promote_dispatches_and_removes_while_turn_is_running")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let (mut a, id, record) =
        start_queue_turn(&handle, &workdir, "interrupt-delayed-receipt-queued").await;
    let mut b = QueueWatch::connect(&handle, &workdir, &id).await;
    for (message, behavior) in [
        ("steer now", ActiveTurnBehavior::Steer),
        ("interrupt now", ActiveTurnBehavior::Interrupt),
    ] {
        b.client
            .release_subscription(&b.subscription_id)
            .await
            .unwrap();
        send_prompt_with_message_id_and_behavior(
            &mut a,
            message,
            &id,
            message,
            Some(message),
            Some("queue"),
        )
        .await;
        let ack = receive_send_response(&mut a, message).await;
        assert_eq!(ack["payload"]["deliveryStatus"], "queued", "{ack}");

        // A leaked push from the released subscription would arrive before dispatch below.
        let stale = SyncCursor {
            epoch: "previous-daemon".into(),
            after_seq: b.cursor.after_seq,
        };
        let resync = b
            .client
            .agent_queue_sync(&id, true, Some(stale))
            .await
            .unwrap();
        let sync = resync.sync.unwrap();
        assert_eq!(sync.mode, SyncMode::Snapshot);
        assert_eq!(sync.reason, Some(SyncReason::EpochChanged));
        assert_eq!(resync.snapshot.unwrap().items[0].value.id, message);
        b.subscription_id = resync.subscription_id.unwrap();
        b.cursor = SyncCursor {
            epoch: sync.epoch,
            after_seq: sync.head_seq,
        };

        let promoted = b
            .client
            .agent_queue_promote(&id, message, behavior)
            .await
            .unwrap();
        assert!(
            promoted.promoted && promoted.error.is_null(),
            "{promoted:?}"
        );
        let dispatching = b.next_delta().await;
        assert_eq!(dispatching.upserts[0].value.id, message);
        assert_eq!(dispatching.upserts[0].value.state, QueueState::Dispatching);
        if behavior == ActiveTurnBehavior::Interrupt {
            wait_for_recorded_control_request(&record, "interrupt").await;
            assert_eq!(recorded_user_prompts(&record, message), 0);
            let miss = b.client.agent_queue_withdraw(&id, message).await.unwrap();
            assert!(!miss.withdrawn && miss.error.is_null(), "{miss:?}");
            assert_eq!(
                miss.reason.as_value(),
                Some(&AgentQueueMissReason::AlreadyDispatching)
            );
            std::fs::write(record.join("release-interrupt-receipt"), "release").unwrap();
        }
        let delivery = b.next_delta().await;
        assert_eq!(delivery.removals[0].id, message);
        wait_for_recorded_user_prompt(&record, message).await;
        assert_eq!(recorded_user_prompts(&record, message), 1);
        if behavior == ActiveTurnBehavior::Steer {
            assert_eq!(recorded_user_frames(&record)[1]["priority"], "next");
        }
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_holds_queued_follow_up_until_next_direct_prompt() {
    let Some(_) = require_fake_claude("cancel_holds_queued_follow_up_until_next_direct_prompt")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");

    let mut create_message = create_agent_message("create-held-follow-up", &cwd, "interrupt", None);
    create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env")
        .insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            Value::String(record_dir.to_string_lossy().into_owned()),
        );
    let agent_id =
        create_agent_with_message(&mut client, "create-held-follow-up", create_message).await;

    send_prompt(
        &mut client,
        "send-held-follow-up-initial",
        &agent_id,
        "hold a turn open",
    )
    .await;
    let mut initial_accepted = false;
    let mut saw_initial_turn_started = false;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-held-follow-up-initial")
        {
            initial_accepted = message
                .pointer("/payload/accepted")
                .and_then(Value::as_bool)
                == Some(true);
        }
        saw_initial_turn_started |= is_stream_event(&message, "turn_started");
        if initial_accepted && saw_initial_turn_started {
            break;
        }
    }
    assert!(initial_accepted, "initial send should be accepted");
    assert!(
        saw_initial_turn_started,
        "turn did not start before cancellation"
    );
    wait_for_recorded_user_frames(&record_dir, 1).await;

    let mut watcher = QueueWatch::connect(&handle, &workdir, &agent_id).await;
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-held-follow-up",
        &agent_id,
        "held follow-up",
        Some("held-follow-up-message"),
        Some("queue"),
    )
    .await;
    let queued = receive_send_response(&mut client, "send-held-follow-up").await;
    assert_eq!(
        queued.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "queued follow-up should be accepted: {queued}"
    );
    assert_eq!(
        queued
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "follow-up should remain queued while the first turn runs: {queued}"
    );

    send_session_message(
        &mut client,
        json!({
            "type": "cancel_agent_request",
            "requestId": "cancel-held-follow-up",
            "agentId": agent_id.as_str(),
        }),
    )
    .await;

    let mut saw_cancel_response = false;
    let mut saw_turn_canceled = false;
    let mut saw_idle = false;
    for _ in 0..64 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("cancel-held-follow-up")
        {
            saw_cancel_response = true;
        }
        saw_turn_canceled |= is_stream_event(&message, "turn_canceled");
        saw_idle |= is_status(&message, "idle");
        if saw_cancel_response && saw_turn_canceled && saw_idle {
            break;
        }
    }
    assert!(saw_cancel_response, "missing cancel_agent_response");
    assert!(saw_turn_canceled, "missing turn_canceled stream event");
    assert!(saw_idle, "agent did not become idle after cancellation");
    assert!(!watcher.next_delta().await.upserts[0].value.held);
    let held = watcher.next_delta().await;
    assert!(held.meta.unwrap().held);
    assert!(held.upserts[0].value.held);

    assert_no_turn_started_for_agent(&mut client, &agent_id, Duration::from_millis(250)).await;
    assert_eq!(
        recorded_user_frames(&record_dir).len(),
        1,
        "the canceled turn must not flush the held follow-up"
    );

    send_prompt(
        &mut client,
        "send-held-follow-up-release",
        &agent_id,
        "release with a direct prompt",
    )
    .await;
    wait_for_recorded_user_frames(&record_dir, 3).await;
    let prompts = recorded_user_frames(&record_dir)
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        prompts.len(),
        3,
        "unexpected provider prompt order: {prompts:?}"
    );
    assert_eq!(prompts[0].as_str(), "hold a turn open");
    assert_eq!(prompts[1].as_str(), "release with a direct prompt");
    assert_eq!(prompts[2].as_str(), "held follow-up");
    let reopened = watcher.next_delta().await;
    assert!(!reopened.meta.unwrap().held);
    assert!(!reopened.upserts[0].value.held);

    let mut direct_accepted = false;
    let mut turn_started_count = 0usize;
    let mut turn_completed_count = 0usize;
    let mut saw_final_idle = false;
    for _ in 0..128 {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-held-follow-up-release")
        {
            direct_accepted = message
                .pointer("/payload/accepted")
                .and_then(Value::as_bool)
                == Some(true);
        }
        if is_stream_event(&message, "turn_started") {
            turn_started_count += 1;
        }
        if is_stream_event(&message, "turn_completed") {
            turn_completed_count += 1;
        }
        if direct_accepted && turn_completed_count >= 2 && is_status(&message, "idle") {
            saw_final_idle = true;
            break;
        }
    }

    assert!(direct_accepted, "direct release prompt should be accepted");
    assert!(
        turn_started_count >= 2,
        "direct and released follow-up turns should both start"
    );
    assert!(
        turn_completed_count >= 2,
        "direct and released follow-up turns should both complete"
    );
    assert!(
        saw_final_idle,
        "agent did not become idle after the released follow-up completed"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_send_uses_direct_receipt_and_queue_dispatch_completes_receipt() {
    let Some(_) =
        require_fake_claude("queued_send_uses_direct_receipt_and_queue_dispatch_completes_receipt")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");

    let mut create_message = create_agent_message("create-shared-receipt", &cwd, "stream", None);
    create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env")
        .insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            Value::String(record_dir.to_string_lossy().into_owned()),
        );
    let agent_id =
        create_agent_with_message(&mut client, "create-shared-receipt", create_message).await;

    send_prompt_with_message_id(
        &mut client,
        "send-shared-direct",
        &agent_id,
        "say hello once",
        Some("shared-receipt-direct"),
    )
    .await;
    let direct = receive_send_response(&mut client, "send-shared-direct").await;
    assert_eq!(
        direct.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "direct send should be accepted: {direct}"
    );
    wait_for_recorded_user_frames(&record_dir, 1).await;
    wait_for_agent_status(&mut client, &agent_id, "idle").await;

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-shared-conflict",
        &agent_id,
        "say something different",
        Some("shared-receipt-direct"),
        Some("queue"),
    )
    .await;
    let conflict = receive_send_response(&mut client, "send-shared-conflict").await;
    assert_eq!(
        conflict
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "changed queued reuse should be rejected: {conflict}"
    );
    assert_eq!(
        conflict.pointer("/payload/error").and_then(Value::as_str),
        Some("agent_request_key_conflict")
    );

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-shared-queued",
        &agent_id,
        "queued hello",
        Some("shared-receipt-queued"),
        Some("queue"),
    )
    .await;
    let queued = receive_send_response(&mut client, "send-shared-queued").await;
    assert_eq!(
        queued.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "first queued send should be accepted: {queued}"
    );
    wait_for_recorded_user_frames(&record_dir, 2).await;
    wait_for_agent_status(&mut client, &agent_id, "idle").await;

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-shared-queued-retry",
        &agent_id,
        "queued hello",
        Some("shared-receipt-queued"),
        Some("queue"),
    )
    .await;
    let retry = receive_send_response(&mut client, "send-shared-queued-retry").await;
    assert_eq!(
        retry.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "completed queued retry should be accepted without dispatch: {retry}"
    );

    let duplicate_observed = timeout(
        Duration::from_millis(200),
        wait_for_recorded_user_frames(&record_dir, 3),
    )
    .await
    .is_ok();
    assert!(
        !duplicate_observed,
        "reused message ids dispatched another prompt"
    );
    assert_eq!(
        recorded_user_frames(&record_dir).len(),
        2,
        "only the direct original and first queued send should reach the fake CLI"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_send_reuses_queue_owned_message_without_second_dispatch() {
    let Some(_) =
        require_fake_claude("direct_send_reuses_queue_owned_message_without_second_dispatch")
    else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");
    let queue_message_id = "queue-owned-direct-message";
    let queue_text = "queued direct prompt";

    initialize_agent_database(&home);
    let mut create_message = create_agent_message(
        "create-queue-owned-direct",
        &cwd,
        "interrupt-delayed-receipt",
        None,
    );
    create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env")
        .insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            Value::String(record_dir.to_string_lossy().into_owned()),
        );
    let agent_id =
        create_agent_with_message(&mut client, "create-queue-owned-direct", create_message).await;

    send_prompt(
        &mut client,
        "send-queue-owned-initial",
        &agent_id,
        "hold a turn open",
    )
    .await;
    let initial = receive_send_response(&mut client, "send-queue-owned-initial").await;
    assert_eq!(
        initial
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "initial send should be accepted: {initial}"
    );
    wait_for_agent_status(&mut client, &agent_id, "running").await;

    enqueue_interrupt_owned_message(&home, &agent_id, queue_message_id, queue_text);
    assert_direct_send_follows_queue_owner(
        &mut client,
        &agent_id,
        queue_message_id,
        queue_text,
        "send-queue-owned-conflict-queued",
        "send-queue-owned-retry-queued",
    )
    .await;

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-queue-flush-trigger",
        &agent_id,
        "queue flush trigger",
        Some("queue-flush-trigger"),
        Some("queue"),
    )
    .await;
    let trigger = receive_send_response(&mut client, "send-queue-flush-trigger").await;
    assert_eq!(
        trigger
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "queue flush trigger should be accepted: {trigger}"
    );
    wait_for_recorded_control_request(&record_dir, "interrupt").await;

    assert_direct_send_follows_queue_owner(
        &mut client,
        &agent_id,
        queue_message_id,
        queue_text,
        "send-queue-owned-conflict-dispatching",
        "send-queue-owned-retry-dispatching",
    )
    .await;
    assert_eq!(
        recorded_user_prompts(&record_dir, queue_text),
        0,
        "the dispatching queue row should still own the prompt before the interrupt is released"
    );

    std::fs::write(record_dir.join("release-interrupt-receipt"), "release")
        .expect("release the fake Claude interrupt receipt");
    wait_for_recorded_user_prompt(&record_dir, queue_text).await;
    let duplicate_observed = timeout(Duration::from_millis(200), async {
        loop {
            if recorded_user_prompts(&record_dir, queue_text) >= 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    assert!(
        !duplicate_observed,
        "matching direct retry dispatched a second copy of the queue-owned prompt"
    );
    assert_eq!(
        recorded_user_prompts(&record_dir, queue_text),
        1,
        "queue-owned prompt should reach the fake CLI exactly once"
    );
    assert_eq!(
        recorded_user_prompts(&record_dir, "changed direct prompt"),
        0,
        "conflicting direct prompt should never reach the fake CLI"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_id_retry_with_only_surrounding_whitespace_difference_replays_without_dispatch() {
    let Some(_) = require_fake_claude(
        "message_id_retry_with_only_surrounding_whitespace_difference_replays_without_dispatch",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");

    let mut create_message =
        create_agent_message("create-whitespace-receipt", &cwd, "stream", None);
    create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env")
        .insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            Value::String(record_dir.to_string_lossy().into_owned()),
        );
    let agent_id =
        create_agent_with_message(&mut client, "create-whitespace-receipt", create_message).await;

    send_prompt_with_message_id(
        &mut client,
        "send-whitespace-original",
        &agent_id,
        "\u{feff}\u{3000}say hello once\u{2028}\n",
        Some("whitespace-message-1"),
    )
    .await;
    let original = receive_send_response(&mut client, "send-whitespace-original").await;
    assert_eq!(
        original
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "original send should be accepted: {original}"
    );
    wait_for_recorded_user_frames(&record_dir, 1).await;

    send_prompt_with_message_id(
        &mut client,
        "send-whitespace-retry",
        &agent_id,
        "\t say hello once\u{feff}",
        Some("whitespace-message-1"),
    )
    .await;
    let retry = receive_send_response(&mut client, "send-whitespace-retry").await;
    assert_eq!(
        retry.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "whitespace-equivalent retry should replay the accepted outcome: {retry}"
    );

    let duplicate_observed = timeout(
        Duration::from_millis(200),
        wait_for_recorded_user_frames(&record_dir, 2),
    )
    .await
    .is_ok();
    assert!(
        !duplicate_observed,
        "whitespace-equivalent retry dispatched a second prompt"
    );
    assert_eq!(
        recorded_user_frames(&record_dir).len(),
        1,
        "whitespace-equivalent retry must not dispatch another prompt"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_message_id_replays_without_second_dispatch_and_rejects_conflicts() {
    let Some(_) = require_fake_claude(
        "direct_message_id_replays_without_second_dispatch_and_rejects_conflicts",
    ) else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record_dir = workdir.path().join("fake-claude-record");

    let mut create_message = create_agent_message("create-dedupe", &cwd, "stream", None);
    create_message
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("create message includes env")
        .insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            Value::String(record_dir.to_string_lossy().into_owned()),
        );
    let agent_id = create_agent_with_message(&mut client, "create-dedupe", create_message).await;

    send_prompt_with_message_id(
        &mut client,
        "send-dedupe-original",
        &agent_id,
        "say hello once",
        Some("dedupe-message-1"),
    )
    .await;
    let original = receive_send_response(&mut client, "send-dedupe-original").await;
    assert_eq!(
        original
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "original send should be accepted: {original}"
    );
    wait_for_recorded_user_frames(&record_dir, 1).await;

    send_prompt_with_message_id(
        &mut client,
        "send-dedupe-retry",
        &agent_id,
        "say hello once",
        Some("dedupe-message-1"),
    )
    .await;
    let retry = receive_send_response(&mut client, "send-dedupe-retry").await;
    assert_eq!(
        retry.pointer("/payload/accepted").and_then(Value::as_bool),
        Some(true),
        "matching retry should replay the accepted outcome: {retry}"
    );

    send_prompt_with_message_id(
        &mut client,
        "send-dedupe-conflict",
        &agent_id,
        "say something different",
        Some("dedupe-message-1"),
    )
    .await;
    let conflict = receive_send_response(&mut client, "send-dedupe-conflict").await;
    assert_eq!(
        conflict
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "conflicting reuse should be rejected: {conflict}"
    );
    assert_eq!(
        conflict.pointer("/payload/error").and_then(Value::as_str),
        Some("agent_request_key_conflict")
    );

    let duplicate_observed = timeout(
        Duration::from_millis(200),
        wait_for_recorded_user_frames(&record_dir, 2),
    )
    .await
    .is_ok();
    assert!(
        !duplicate_observed,
        "matching retry or conflicting reuse dispatched a second prompt"
    );
    let user_frames = recorded_user_frames(&record_dir);
    assert_eq!(
        user_frames.len(),
        1,
        "matching retry and conflicting reuse must not dispatch another prompt: {user_frames:?}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_fetch_agent_and_fetch_agents_include_live_permission_state() {
    let Some(_) =
        require_fake_claude("late_fetch_agent_and_fetch_agents_include_live_permission_state")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut creator = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent_id = create_agent(
        &mut creator,
        "create-live-permission",
        &cwd,
        "permission-allow",
    )
    .await;

    send_prompt(
        &mut creator,
        "send-live-permission",
        &agent_id,
        "run a tool that needs permission",
    )
    .await;
    let mut permission_request_id = None;
    for _ in 0..64 {
        let message = receive_session_message(&mut creator).await;
        if message.get("type").and_then(Value::as_str) == Some("agent_permission_request") {
            permission_request_id = message
                .pointer("/payload/request/id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            break;
        }
    }
    let permission_request_id =
        permission_request_id.expect("permission request should be pending before the late fetch");

    let mut late_client = connect_with_hello(handle.local_addr()).await;
    send_session_message(
        &mut late_client,
        json!({
            "type": "fetch_agent_request",
            "requestId": "fetch-live-permission",
            "agentId": agent_id,
        }),
    )
    .await;
    let fetch = receive_session_type(&mut late_client, "fetch_agent_response").await;
    let agent = fetch
        .pointer("/payload/agent")
        .expect("fetch_agent response should include the agent");
    assert!(
        agent
            .pointer("/activeTurn/turnId")
            .is_some_and(Value::is_string),
        "fetch_agent should include the live active turn: {agent}"
    );
    assert!(
        agent
            .pointer("/pendingPermissions")
            .and_then(Value::as_array)
            .is_some_and(|permissions| permissions.iter().any(|permission| {
                permission.get("id").and_then(Value::as_str) == Some(permission_request_id.as_str())
            })),
        "fetch_agent should include the pending permission: {agent}"
    );

    send_session_message(
        &mut late_client,
        json!({
            "type": "fetch_agents_request",
            "requestId": "list-live-permission",
            "page": {"limit": 20}
        }),
    )
    .await;
    let list = receive_session_type(&mut late_client, "fetch_agents_response").await;
    let entries = list
        .pointer("/payload/entries")
        .and_then(Value::as_array)
        .expect("fetch_agents response should include entries");
    let entry = entries
        .iter()
        .find(|entry| entry.pointer("/agent/id").and_then(Value::as_str) == Some(agent_id.as_str()))
        .expect("created agent should appear in fetch_agents");
    assert!(
        entry
            .pointer("/agent/activeTurn/turnId")
            .is_some_and(Value::is_string),
        "fetch_agents should include the live active turn: {entry}"
    );
    assert!(
        entry
            .pointer("/agent/pendingPermissions")
            .and_then(Value::as_array)
            .is_some_and(|permissions| permissions.iter().any(|permission| {
                permission.get("id").and_then(Value::as_str) == Some(permission_request_id.as_str())
            })),
        "fetch_agents should include the pending permission: {entry}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn peer_message_steers_only_with_capability_and_projects_as_tool_call() {
    let Some(_) =
        require_fake_claude("peer_message_steers_only_with_capability_and_projects_as_tool_call")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut hello = hello_message(None);
    hello["capabilities"] = json!({"agent_active_turn_behaviors":true});
    let mut modern = connect_with_hello_message(handle.local_addr(), hello).await;
    let record = workdir.path().join("peer-record");
    let mut create = create_agent_message(
        "recipient",
        &workdir.path().to_string_lossy(),
        "interrupt",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut modern, "recipient", create).await;
    send_prompt(&mut modern, "start", &id, "hold").await;
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut modern, &id, "running").await;

    let peer = json!({
        "type":"send_agent_message_request", "requestId":"modern", "agentId":id,
        "sourceAgentId":"peer", "sourceAgentServerId":"remote", "text":"  Hi🌏"
    });
    send_session_message(&mut modern, peer.clone()).await;
    let response = receive_send_response(&mut modern, "modern").await;
    assert_eq!(
        response["payload"]["activeTurnBehavior"], "steer",
        "{response}"
    );
    let message_id = response["payload"]["messageId"]
        .as_str()
        .expect("generated message id");
    wait_for_recorded_user_frames(&record, 2).await;
    let steer = &recorded_user_frames(&record)[1];
    assert_eq!(steer["priority"], "next", "{steer}");
    assert_eq!(
        steer["message"]["content"][0]["text"],
        format!(
            "Hi🌏\n\n<paseo-message kind=\"agent-message\" message-id=\"{message_id}\" source-agent-id=\"peer\" source-server-id=\"remote\" length=\"4\"/>"
        )
    );

    send_session_message(
        &mut modern,
        json!({
            "type":"fetch_agent_timeline_request", "requestId":"timeline", "agentId":id,
            "direction":"tail", "projection":"projected"
        }),
    )
    .await;
    let timeline = receive_session_type(&mut modern, "fetch_agent_timeline_response").await;
    let items = timeline["payload"]["entries"]
        .as_array()
        .expect("timeline entries")
        .iter()
        .map(|entry| &entry["item"]);
    let mut calls = items.clone().filter(|item| item["name"] == "agent_message");
    let call = calls
        .next()
        .unwrap_or_else(|| panic!("missing peer call: {timeline}"));
    assert!(calls.next().is_none(), "{timeline}");
    assert_eq!(call["type"], "tool_call");
    assert_eq!(call["callId"], format!("paseo-agent-message:{message_id}"));
    assert_eq!(call["status"], "completed");
    assert_eq!(call.get("error"), Some(&Value::Null));
    assert_eq!(
        call["detail"],
        json!({"type":"plain_text","text":"Hi🌏","icon":"bot"})
    );
    assert_eq!(
        call["agentMessage"],
        json!({"event":"message","sender":{"id":"peer","serverId":"remote"},"text":"Hi🌏"})
    );
    let users = items
        .filter(|item| item["type"] == "user_message")
        .map(|item| &item["text"])
        .collect::<Vec<_>>();
    assert_eq!(users, vec![&json!("hold")], "{timeline}");

    let mut legacy = connect_with_hello(handle.local_addr()).await;
    let mut queued = peer.clone();
    queued["requestId"] = json!("legacy");
    queued["text"] = json!("wait");
    send_session_message(&mut legacy, queued).await;
    let response = receive_send_response(&mut legacy, "legacy").await;
    assert_eq!(
        response["payload"]["activeTurnBehavior"], "queue",
        "{response}"
    );
    assert_eq!(response["payload"]["deliveryStatus"], "queued");
    assert_eq!(recorded_user_frames(&record).len(), 2);
    let mut urgent = peer;
    urgent["requestId"] = json!("follow-up");
    urgent["messageId"] = json!("client-follow-up");
    urgent["text"] = json!("  ask  ");
    urgent["attachments"] =
        json!([{"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"old"}]);
    send_session_message(&mut modern, urgent).await;
    let response = receive_send_response(&mut modern, "follow-up").await;
    assert_eq!(
        response["payload"]["activeTurnBehavior"], "steer",
        "{response}"
    );
    wait_for_recorded_user_frames(&record, 3).await;
    let frames = recorded_user_frames(&record);
    let batch = &frames[2];
    assert_eq!(batch["priority"], "next");
    let content = &batch["message"]["content"];
    assert!(
        content[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("wait\n\n<paseo-message "),
        "{batch}"
    );
    assert!(
        content[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("old\n\nask\n\n<paseo-message "),
        "{batch}"
    );

    send_session_message(
        &mut modern,
        json!({
            "type":"fetch_agent_timeline_request", "requestId":"batch", "agentId":id,
            "direction":"tail", "projection":"projected"
        }),
    )
    .await;
    let timeline = receive_session_type(&mut modern, "fetch_agent_timeline_response").await;
    let entries = timeline["payload"]["entries"].as_array().unwrap();
    let prompt = entries
        .iter()
        .find(|entry| entry["item"]["type"] == "user_message")
        .unwrap();
    assert_eq!(prompt["item"]["author"]["accountId"], "owner", "{timeline}");
    let turn = &prompt["turnId"];
    assert!(turn.is_string(), "{timeline}");
    let mut bodies = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry["item"]["name"] == "agent_message")
    {
        assert_eq!(&entry["turnId"], turn, "{timeline}");
        bodies.push(entry["item"]["agentMessage"]["text"].as_str().unwrap());
    }
    assert_eq!(bodies, ["Hi🌏", "wait", "old\n\nask"]);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn plan_approval_updates_reported_mode_once() {
    let Some(_) = require_fake_claude("plan_approval_updates_reported_mode_once") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let record = workdir.path().join("plan-record");
    let mut create = create_agent_message(
        "plan",
        &workdir.path().to_string_lossy(),
        "permission-plan",
        None,
    );
    create["config"]["modeId"] = json!("plan");
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "plan", create).await;
    send_prompt(&mut client, "start", &id, "plan").await;
    let permission = receive_session_type(&mut client, "agent_permission_request").await;
    send_session_message(
        &mut client,
        json!({
            "type":"agent_permission_response", "agentId":id,
            "requestId":permission["payload"]["request"]["id"],
            "response":{"behavior":"allow","selectedActionId":"implement"}
        }),
    )
    .await;
    receive_session_type(&mut client, "agent_permission_resolved").await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    send_session_message(
        &mut client,
        json!({"type":"fetch_agent_request","agentId":id,"requestId":"after-plan"}),
    )
    .await;
    let fetched = receive_session_type(&mut client, "fetch_agent_response").await;
    assert_eq!(
        fetched["payload"]["agent"]["currentModeId"], "acceptEdits",
        "{fetched}"
    );
    assert_eq!(
        recorded_frames(&record)
            .iter()
            .filter(|frame| frame["request"]["subtype"] == "set_permission_mode"
                && frame["request"]["mode"] == "acceptEdits")
            .count(),
        1
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn invalid_question_answer_reports_actionable_error_and_allows_retry() {
    let Some(_) =
        require_fake_claude("invalid_question_answer_reports_actionable_error_and_allows_retry")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let id = create_agent(
        &mut client,
        "question",
        &workdir.path().to_string_lossy(),
        "permission-question",
    )
    .await;
    send_prompt(&mut client, "start", &id, "ask").await;
    let permission = receive_session_type(&mut client, "agent_permission_request").await;
    let request_id = permission["payload"]["request"]["id"]
        .as_str()
        .expect("request id");
    let mut answer = json!({
        "type":"agent_permission_response","agentId":id,"requestId":request_id,
        "response":{"behavior":"allow"}
    });
    send_session_message(&mut client, answer.clone()).await;
    let error = receive_session_type(&mut client, "rpc_error").await;
    assert_eq!(error["payload"]["code"], "handler_error");
    assert_eq!(
        error["payload"]["error"],
        format!(
            "Request failed: Permission request '{request_id}' requires updatedInput.answers keyed by a question's full text or header, with a non-empty string value. The request is still pending; retry with that shape."
        )
    );
    answer["response"]["updatedInput"] = json!({"answers":{"Color":"green"}});
    send_session_message(&mut client, answer).await;
    receive_session_type(&mut client, "agent_permission_resolved").await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_start_of_first_batch_holds_later_mode_batch_before_it_dispatches() {
    let Some(_) = require_fake_claude(
        "rejected_start_of_first_batch_holds_later_mode_batch_before_it_dispatches",
    ) else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    handle
        .set_peer_window_for_tests(Duration::from_millis(500), Duration::from_millis(1000))
        .await;
    let (mut client, id, record) =
        create_queue_recipient(&handle, &workdir, "reject-first-turn").await;
    for (request, text, mode) in [
        ("first", "first mode prompt", "plan"),
        ("second", "second mode prompt", "default"),
    ] {
        send_session_message(
            &mut client,
            json!({
                "type":"send_agent_message_request","agentId":id,"requestId":request,
                "messageId":request,"sourceAgentId":"peer","text":text,
                "activeTurnBehavior":"queue","sessionMode":mode
            }),
        )
        .await;
        let response = receive_send_response(&mut client, request).await;
        assert_eq!(
            response["payload"]["deliveryStatus"], "queued",
            "{response}"
        );
    }
    wait_for_recorded_user_frames(&record, 1).await;
    let frames = recorded_user_frames(&record);
    let first_text = frames[0]["message"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(first_text.contains("first mode prompt"), "{first_text}");
    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&database);
    bounded(async {
        loop {
            let rows = queue.list_by_recipient(&id).unwrap();
            if rows.len() == 2
                && rows
                    .iter()
                    .all(|row| row.held && row.state == QueuedMessageState::Queued)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let frames = recorded_user_frames(&record);
    assert_eq!(
        frames.len(),
        1,
        "the later mode batch must wait for the first batch's start failure: {frames:?}"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_queued_start_hands_the_row_back_held_without_waiting_for_the_start_timeout() {
    let Some(_) = require_fake_claude(
        "stop_before_queued_start_hands_the_row_back_held_without_waiting_for_the_start_timeout",
    ) else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let (mut client, id, record) =
        create_queue_recipient(&handle, &workdir, "interrupt-before-start").await;
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "queued-before-start",
        &id,
        "wait for start",
        Some("before-start"),
        Some("queue"),
    )
    .await;
    let response = receive_send_response(&mut client, "queued-before-start").await;
    assert_eq!(response["payload"]["accepted"], true, "{response}");
    assert_eq!(
        response["payload"]["deliveryStatus"], "queued",
        "{response}"
    );
    wait_for_recorded_user_frames(&record, 1).await;

    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&database);
    let rows = queue.list_by_recipient(&id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        QueuedMessageState::Dispatching,
        "the queued prompt should await its run start"
    );

    send_session_message(
        &mut client,
        json!({
            "type":"cancel_agent_request","requestId":"cancel-before-start","agentId":id.as_str()
        }),
    )
    .await;
    let cancel = loop {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("cancel-before-start")
        {
            break message;
        }
    };
    assert!(
        cancel.pointer("/payload/error").is_some_and(Value::is_null),
        "{cancel}"
    );

    // The row must leave Dispatching promptly instead of waiting for the 120s start timeout.
    bounded(async {
        loop {
            let rows = queue.list_by_recipient(&id).unwrap();
            if rows.len() == 1 && rows[0].state == QueuedMessageState::Queued && rows[0].held {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(recorded_user_prompts(&record, "wait for start"), 1);
    wait_for_agent_status(&mut client, &id, "idle").await;

    // A later direct prompt reopens the held queue and the row dispatches normally.
    send_prompt(&mut client, "reopen", &id, "reopen queue").await;
    wait_for_recorded_user_frames(&record, 3).await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    assert_eq!(recorded_user_prompts(&record, "reopen queue"), 1);
    assert_eq!(recorded_user_prompts(&record, "wait for start"), 2);
    bounded(async {
        loop {
            if queue.list_by_recipient(&id).unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_received_run_start_keeps_queued_delivery() {
    let Some(_) = require_fake_claude("stop_after_received_run_start_keeps_queued_delivery") else {
        return;
    };
    let (home, workdir, handle) = start_fake_daemon().await;
    let (mut client, id, record) =
        create_queue_recipient(&handle, &workdir, "queued-start-before-stop").await;
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "queued-start",
        &id,
        "queued before start",
        Some("queued-start"),
        Some("queue"),
    )
    .await;
    let response = receive_send_response(&mut client, "queued-start").await;
    assert_eq!(response["payload"]["accepted"], true, "{response}");
    assert_eq!(
        response["payload"]["deliveryStatus"], "queued",
        "{response}"
    );
    wait_for_recorded_user_frames(&record, 1).await;

    // Hold the actor inside a config change. The fake announces the queued turn's start
    // and then waits for the test before answering the control request.
    send_session_message(
        &mut client,
        json!({
            "type":"set_agent_mode_request","requestId":"hold-config",
            "agentId":id.as_str(),"modeId":"plan"
        }),
    )
    .await;
    wait_for_recorded_control_request(&record, "set_permission_mode").await;
    send_session_message(
        &mut client,
        json!({
            "type":"cancel_agent_request","requestId":"stop-after-start","agentId":id.as_str()
        }),
    )
    .await;
    std::fs::write(record.join("release-config"), "release").unwrap();

    let cancel = loop {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("stop-after-start")
        {
            break message;
        }
    };
    assert!(
        cancel.pointer("/payload/error").is_some_and(Value::is_null),
        "{cancel}"
    );

    let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&database);
    bounded(async {
        loop {
            if queue.list_by_recipient(&id).unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(recorded_user_prompts(&record, "queued before start"), 1);
    wait_for_agent_status(&mut client, &id, "idle").await;

    // Reopening the queue must not dispatch the already-delivered prompt again.
    send_prompt(&mut client, "reopen", &id, "reopen queue").await;
    wait_for_recorded_user_prompt(&record, "reopen queue").await;
    wait_for_agent_status(&mut client, &id, "idle").await;
    assert_eq!(recorded_user_prompts(&record, "queued before start"), 1);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_after_interrupt_joins_replacement_not_canceled_prompt() {
    let Some(_) =
        require_fake_claude("steer_after_interrupt_joins_replacement_not_canceled_prompt")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-merge-steer",
        &cwd,
        "interrupt-replace-merge-steer",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-merge-steer", create).await;

    send_prompt(&mut client, "send-a", &id, "prompt a").await;
    wait_for_recorded_user_frames(&record, 1).await;
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-c",
        &id,
        "prompt c",
        Some("prompt-c"),
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-b",
        &id,
        "prompt b",
        Some("prompt-b"),
        Some("steer"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;
    let frames = recorded_user_frames(&record);
    assert_eq!(frames[2]["priority"], "next", "{frames:?}");

    let mut responses = std::collections::HashMap::new();
    let mut saw_completion = false;
    while !(responses.contains_key("send-a")
        && responses.contains_key("send-c")
        && responses.contains_key("send-b")
        && saw_completion)
    {
        let message = receive_session_message(&mut client).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && let Some(request_id) = message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
        {
            responses.insert(request_id.to_owned(), message.clone());
        }
        saw_completion |= is_stream_event(&message, "turn_completed");
    }

    let replaced = &responses["send-a"];
    assert_eq!(replaced["payload"]["accepted"], false, "{replaced}");
    assert!(
        !replaced["payload"]["error"].is_null(),
        "the replaced prompt's start wait must fail: {replaced}"
    );
    let replacement = &responses["send-c"];
    assert_eq!(replacement["payload"]["accepted"], true, "{replacement}");
    assert!(replacement["payload"]["error"].is_null(), "{replacement}");
    let steer = &responses["send-b"];
    assert_eq!(steer["payload"]["accepted"], true, "{steer}");
    assert!(steer["payload"]["error"].is_null(), "{steer}");
    assert!(
        saw_completion,
        "merged replacement and steer run did not complete"
    );
    wait_for_agent_status(&mut client, &id, "idle").await;
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_interrupt_withdraws_unstarted_prompt() {
    let Some(_) = require_fake_claude("late_interrupt_withdraws_unstarted_prompt") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-late-still-queued",
        &cwd,
        "interrupt-late-queued-starts",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-late-still-queued", create).await;

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-x",
        &id,
        "prompt x",
        None,
        Some("interrupt"),
    )
    .await;
    let x_response = receive_send_response(&mut client, "send-x").await;
    assert_eq!(x_response["payload"]["accepted"], true, "{x_response}");
    wait_for_recorded_user_frames(&record, 1).await;

    // A is submitted while X runs but stays unstarted. C's interrupting send withdraws A
    // with cancel_async_message before interrupting, so A's start wait fails and it never
    // starts; the replacement C must still run.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-a",
        &id,
        "prompt a",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    let a_uuid = recorded_user_frames(&record)[1]["uuid"]
        .as_str()
        .expect("prompt a uuid")
        .to_owned();
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-c",
        &id,
        "prompt c",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;

    let mut responses = std::collections::HashMap::new();
    let mut started_turns = std::collections::HashSet::new();
    while !(responses.contains_key("send-a") && responses.contains_key("send-c")) {
        let message = bounded(receive_session_message(&mut client)).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && let Some(request_id) = message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
        {
            responses.insert(request_id.to_owned(), message.clone());
        }
        if is_stream_event(&message, "turn_started")
            && let Some(turn_id) = message
                .pointer("/payload/event/turnId")
                .and_then(Value::as_str)
        {
            started_turns.insert(turn_id.to_owned());
        }
    }
    let a_response = &responses["send-a"];
    assert_eq!(
        a_response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "the withdrawn prompt must be reported as replaced: {a_response}"
    );
    assert_eq!(
        a_response.pointer("/payload/error").and_then(Value::as_str),
        Some(format!("Agent {id} run finished before starting").as_str()),
        "{a_response}"
    );
    assert!(
        !started_turns.contains(&a_uuid),
        "the withdrawn prompt must never start: {started_turns:?}"
    );
    let c_response = &responses["send-c"];
    assert_eq!(
        c_response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "{c_response}"
    );
    assert!(
        c_response
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "{c_response}"
    );
    assert_eq!(recorded_user_prompts(&record, "prompt a"), 1);
    assert_eq!(recorded_user_prompts(&record, "prompt c"), 1);
    let cancelled = recorded_frames(&record)
        .into_iter()
        .filter(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
        })
        .collect::<Vec<_>>();
    assert!(
        cancelled.iter().any(|frame| {
            frame
                .pointer("/request/message_uuid")
                .and_then(Value::as_str)
                == Some(a_uuid.as_str())
        }),
        "the unstarted prompt must be withdrawn with cancel_async_message: {cancelled:?}"
    );
    wait_for_agent_status(&mut client, &id, "idle").await;
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_interrupt_keeps_started_prompt_send_successful() {
    let Some(_) = require_fake_claude("late_interrupt_keeps_started_prompt_send_successful") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-late-queue-started",
        &cwd,
        "interrupt-late-queue-started",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-late-queue-started", create).await;

    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-a",
        &id,
        "prompt a",
        None,
        Some("interrupt"),
    )
    .await;
    let a_response = receive_send_response(&mut client, "send-a").await;
    assert_eq!(a_response["payload"]["accepted"], true, "{a_response}");
    wait_for_recorded_user_frames(&record, 1).await;

    // B is submitted while A runs but stays unstarted, awaiting its run start.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-b",
        &id,
        "prompt b",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;

    // C interrupts while B is pending. Claude starts B before answering the interrupt
    // receipt and names it in neither still_queued nor cancelled; B's send must succeed.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-c",
        &id,
        "prompt c",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;

    let b_response = loop {
        let message = bounded(receive_session_message(&mut client)).await;
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
            && message
                .pointer("/payload/requestId")
                .and_then(Value::as_str)
                == Some("send-b")
        {
            break message;
        }
    };
    assert_eq!(
        b_response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "the prompt Claude started before the receipt must succeed: {b_response}"
    );
    assert!(
        b_response
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "{b_response}"
    );
    assert_eq!(recorded_user_prompts(&record, "prompt b"), 1);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_withdraws_queued_prompt_before_starting_it() {
    let Some(_) = require_fake_claude("stop_withdraws_queued_prompt_before_starting_it") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-stop-withdraw",
        &cwd,
        "interrupt-late-queued-starts",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-stop-withdraw", create).await;

    send_prompt(&mut client, "send-first", &id, "first prompt").await;
    let first_response = receive_send_response(&mut client, "send-first").await;
    assert_eq!(
        first_response["payload"]["accepted"], true,
        "{first_response}"
    );
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "running").await;

    // The interrupting send interrupts the first turn (the fake keeps it active) and the
    // second prompt stays queued in Claude without starting.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-second",
        &id,
        "second prompt",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    let second_uuid = recorded_user_frames(&record)[1]["uuid"]
        .as_str()
        .expect("second prompt uuid")
        .to_owned();

    send_session_message(
        &mut client,
        json!({
            "type":"cancel_agent_request","requestId":"stop-queued","agentId":id.as_str()
        }),
    )
    .await;
    let mut second_response = None;
    let cancel = bounded(async {
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("stop-queued")
            {
                return message;
            }
            if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("send-second")
            {
                second_response = Some(message);
            }
        }
    })
    .await;
    assert!(
        cancel.pointer("/payload/error").is_some_and(Value::is_null),
        "{cancel}"
    );
    let second_response = match second_response {
        Some(response) => response,
        None => receive_send_response(&mut client, "send-second").await,
    };
    assert_eq!(
        second_response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "the queued prompt withdrawn by Stop must fail its start wait: {second_response}"
    );
    assert_eq!(
        second_response
            .pointer("/payload/error")
            .and_then(Value::as_str),
        Some(format!("Agent {id} run was canceled before starting").as_str()),
        "{second_response}"
    );
    let cancelled = recorded_frames(&record)
        .into_iter()
        .filter(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
        })
        .collect::<Vec<_>>();
    assert!(
        cancelled.iter().any(|frame| {
            frame
                .pointer("/request/message_uuid")
                .and_then(Value::as_str)
                == Some(second_uuid.as_str())
        }),
        "Stop must withdraw the queued prompt with cancel_async_message: {cancelled:?}"
    );

    wait_for_agent_status(&mut client, &id, "idle").await;
    send_prompt(&mut client, "send-third", &id, "third prompt").await;
    wait_for_recorded_user_frames(&record, 3).await;
    let third_uuid = recorded_user_frames(&record)[2]["uuid"]
        .as_str()
        .expect("third prompt uuid")
        .to_owned();
    let mut third_response = None;
    let mut started_turns = Vec::new();
    let mut completed_turns = Vec::new();
    let idle_status = bounded(async {
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("send-third")
            {
                third_response = Some(message.clone());
            }
            if is_stream_event(&message, "turn_started")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                started_turns.push(turn_id.to_owned());
            }
            if is_stream_event(&message, "turn_completed")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                completed_turns.push(turn_id.to_owned());
            }
            if third_response.is_some()
                && started_turns.contains(&third_uuid)
                && completed_turns.contains(&third_uuid)
            {
                break;
            }
        }
        let request_id = "fetch-after-third-completed";
        send_session_message(
            &mut client,
            json!({
                "type":"fetch_agent_request",
                "requestId":request_id,
                "agentId":id.as_str()
            }),
        )
        .await;
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("fetch_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some(request_id)
            {
                return message
                    .pointer("/payload/agent/status")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            if is_stream_event(&message, "turn_started")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                started_turns.push(turn_id.to_owned());
            }
            if is_stream_event(&message, "turn_completed")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                completed_turns.push(turn_id.to_owned());
            }
        }
    })
    .await;
    assert_eq!(
        idle_status.as_deref(),
        Some("idle"),
        "agent must be idle after the replacement completed: response={third_response:?} started={started_turns:?} completed={completed_turns:?}"
    );
    let third_response = third_response.expect("third prompt response");
    assert_eq!(
        third_response["payload"]["accepted"], true,
        "{third_response}"
    );
    assert!(
        started_turns.contains(&third_uuid),
        "the replacement prompt must start: {started_turns:?}"
    );
    assert!(
        completed_turns.contains(&third_uuid),
        "the replacement prompt must complete: {completed_turns:?}"
    );
    assert!(
        !started_turns.contains(&second_uuid),
        "the withdrawn prompt must never start: {started_turns:?}"
    );
    assert!(
        !completed_turns.contains(&second_uuid),
        "the withdrawn prompt must never complete: {completed_turns:?}"
    );
    assert_eq!(
        completed_turns.len(),
        1,
        "only the third prompt may complete: {completed_turns:?}"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_running_turn_while_withdrawing_queued_prompt() {
    let Some(_) =
        require_fake_claude("stop_interrupts_running_turn_while_withdrawing_queued_prompt")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-stop-interrupt-withdraw",
        &cwd,
        "interrupt-late-queued-starts",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-stop-interrupt-withdraw", create).await;

    send_prompt(&mut client, "send-first", &id, "first prompt").await;
    let first_response = receive_send_response(&mut client, "send-first").await;
    assert_eq!(
        first_response["payload"]["accepted"], true,
        "{first_response}"
    );
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "running").await;

    // The interrupting send leaves the second prompt queued unstarted in Claude.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-pending",
        &id,
        "pending prompt",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    let pending_uuid = recorded_user_frames(&record)[1]["uuid"]
        .as_str()
        .expect("pending prompt uuid")
        .to_owned();

    // A steer keeps a turn bound to the live session, so Stop still has to interrupt
    // Claude after withdrawing the queued prompt.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-steer",
        &id,
        "steer prompt",
        None,
        Some("steer"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;

    send_session_message(
        &mut client,
        json!({
            "type":"cancel_agent_request","requestId":"stop-interrupt","agentId":id.as_str()
        }),
    )
    .await;
    let mut pending_response = None;
    let cancel = bounded(async {
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("stop-interrupt")
            {
                return message;
            }
            if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("send-pending")
            {
                pending_response = Some(message);
            }
        }
    })
    .await;
    assert!(
        cancel.pointer("/payload/error").is_some_and(Value::is_null),
        "{cancel}"
    );
    let pending_response = match pending_response {
        Some(response) => response,
        None => receive_send_response(&mut client, "send-pending").await,
    };
    assert_eq!(
        pending_response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "the withdrawn prompt must fail its start wait: {pending_response}"
    );
    assert_eq!(
        pending_response
            .pointer("/payload/error")
            .and_then(Value::as_str),
        Some(format!("Agent {id} run was canceled before starting").as_str()),
        "{pending_response}"
    );
    let frames = recorded_frames(&record);
    let withdraw_at = frames
        .iter()
        .position(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
                && frame
                    .pointer("/request/message_uuid")
                    .and_then(Value::as_str)
                    == Some(pending_uuid.as_str())
        })
        .expect("Stop must withdraw the queued prompt with cancel_async_message");
    assert!(
        frames.iter().skip(withdraw_at + 1).any(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str) == Some("interrupt")
        }),
        "Stop must interrupt the running turn even when it withdraws a queued prompt: {frames:?}"
    );
    wait_for_agent_status(&mut client, &id, "idle").await;
    shutdown_cleanly(handle).await;
}

async fn fixture_mcp_call(f: &mut Fixture, name: &str, args: Value) -> Value {
    let caller = f.id.clone();
    let result = f.call_tool(&caller, name, args).await;
    assert_eq!(result["isError"], false, "{name}: {result}");
    result["structuredContent"].clone()
}

async fn create_recorded_target(f: &mut Fixture, script: &str, record: &std::path::Path) -> String {
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":f.cwd.path(),"title":"Worker"},
                "env":{
                    "PASEO_FAKE_CLAUDE_SCRIPT":script,
                    "PASEO_FAKE_CLAUDE_RECORD_DIR":record,
                }
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    created["agent"]["id"]
        .as_str()
        .expect("created target agent id")
        .to_owned()
}

async fn wait_for_agent_active_turn(f: &mut Fixture, id: &str, turn_id: &str) {
    bounded(async {
        loop {
            let fetched = f
                .client
                .request(
                    json!({
                        "type":"fetch_agent_request","requestId":"fetch-active-turn",
                        "agentId":id
                    }),
                    "fetch_agent_response",
                )
                .await;
            if fetched
                .pointer("/agent/activeTurn/turnId")
                .and_then(Value::as_str)
                == Some(turn_id)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn wait_for_canceled_reports(f: &mut Fixture, count: usize) -> Vec<Value> {
    let caller = f.id.clone();
    timeout(Duration::from_secs(10), async {
        loop {
            let page = f
                .client
                .request(
                    json!({
                        "type":"fetch_agent_timeline_request","agentId":caller.as_str(),
                        "direction":"tail","projection":"projected"
                    }),
                    "fetch_agent_timeline_response",
                )
                .await;
            let items: Vec<_> = page["entries"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|entry| entry["item"].clone())
                .filter(|item| item["name"] == "agent_errored")
                .collect();
            if items.len() >= count {
                return items;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("cancellation report should reach the caller")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_returns_after_interrupt_timeout_and_reports_withdrawn_turn() {
    let Some(_) =
        require_fake_claude("stop_returns_after_interrupt_timeout_and_reports_withdrawn_turn")
    else {
        return;
    };
    let mut f = Fixture::new(None).await;
    f.daemon
        .set_interrupt_session_timeout_for_tests(Duration::from_millis(300));
    let record = f.cwd.path().join("no-response-record");
    let id = create_recorded_target(&mut f, "interrupt-no-response", &record).await;

    // The first prompt holds the turn open; the steer stays queued behind it and carries
    // the finish watch bound to the withdrawn turn.
    let first = fixture_mcp_call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"first prompt"}),
    )
    .await;
    assert!(first["messageId"].is_string(), "{first}");
    wait_for_recorded_user_frames(&record, 1).await;
    let second = fixture_mcp_call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"steer prompt","activeTurnBehavior":"steer"}),
    )
    .await;
    assert!(second["messageId"].is_string(), "{second}");
    wait_for_recorded_user_frames(&record, 2).await;
    let first_uuid = recorded_user_frames(&record)[0]["uuid"]
        .as_str()
        .expect("first prompt uuid")
        .to_owned();

    let cancel = timeout(
        Duration::from_secs(5),
        f.client.request(
            json!({
                "type":"cancel_agent_request","requestId":"stop-no-response","agentId":id.as_str()
            }),
            "cancel_agent_response",
        ),
    )
    .await
    .expect("Stop must return after the interrupt timeout");
    assert!(
        cancel["error"].as_str().is_some_and(|error| {
            error.contains("Timed out interrupting session during cancel")
        }),
        "{cancel}"
    );
    let frames = recorded_frames(&record);
    assert!(
        frames.iter().any(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
                && frame
                    .pointer("/request/message_uuid")
                    .and_then(Value::as_str)
                    == Some(first_uuid.as_str())
        }),
        "Stop must withdraw the unstarted prompt: {frames:?}"
    );
    assert!(
        frames.iter().any(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str) == Some("interrupt")
        }),
        "Stop must send the interrupt that timed out: {frames:?}"
    );
    let notices = wait_for_canceled_reports(&mut f, 1).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("was canceled.")),
        "{notices:?}"
    );
    assert!(finish_subscriptions(f.home.path()).is_empty());
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_before_persisting_withdrawn_turn_cancel_report() {
    let Some(_) =
        require_fake_claude("stop_interrupts_before_persisting_withdrawn_turn_cancel_report")
    else {
        return;
    };
    let mut f = Fixture::new(None).await;
    let record = f.cwd.path().join("cancel-report-order-record");
    let id = create_recorded_target(&mut f, "interrupt-late-queued-starts", &record).await;

    let first = fixture_mcp_call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"first prompt"}),
    )
    .await;
    assert!(first["messageId"].is_string(), "{first}");
    wait_for_recorded_user_frames(&record, 1).await;
    let first_uuid = recorded_user_frames(&record)[0]["uuid"]
        .as_str()
        .expect("first prompt uuid")
        .to_owned();
    wait_for_agent_active_turn(&mut f, &id, &first_uuid).await;

    // The interrupting send leaves the second prompt queued unstarted in Claude.
    fixture_mcp_call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"pending prompt","activeTurnBehavior":"interrupt"}),
    )
    .await;
    wait_for_recorded_user_frames(&record, 2).await;
    let pending_uuid = recorded_user_frames(&record)[1]["uuid"]
        .as_str()
        .expect("pending prompt uuid")
        .to_owned();

    // A steer binds a finish watch to the unstarted prompt without joining the in-flight
    // queue batch, so Stop reports that watch canceled instead of handing it back.
    fixture_mcp_call(
        &mut f,
        "send_agent_prompt",
        json!({"agentId":id,"prompt":"steer prompt","activeTurnBehavior":"steer"}),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;

    let (reached, mut paused) = tokio::sync::mpsc::unbounded_channel();
    f.daemon.gate_cancel_withdrawn_turns_for_tests(reached);
    f.client
        .send_session(json!({
            "type":"cancel_agent_request","requestId":"stop-cancel-report-order","agentId":id.as_str()
        }))
        .await;
    let release = timeout(Duration::from_secs(5), paused.recv())
        .await
        .expect("Stop must reach the withdrawn-turn cancellation report")
        .expect("gate channel stays open");
    let frames = recorded_frames(&record);
    let withdrawn_at = frames
        .iter()
        .position(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
                && frame
                    .pointer("/request/message_uuid")
                    .and_then(Value::as_str)
                    == Some(pending_uuid.as_str())
        })
        .expect("Stop must withdraw the unstarted prompt");
    assert!(
        frames.iter().skip(withdrawn_at + 1).any(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str) == Some("interrupt")
        }),
        "Stop must interrupt before persisting the withdrawn turn's cancellation report: {frames:?}"
    );
    release.send(()).expect("Stop still waits on the gate");
    let cancel = timeout(Duration::from_secs(10), async {
        loop {
            let message = f.client.next_unbounded().await;
            if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("stop-cancel-report-order")
            {
                return message;
            }
        }
    })
    .await
    .expect("cancel response");
    assert!(
        cancel.pointer("/payload/error").is_some_and(Value::is_null),
        "{cancel}"
    );
    let notices = wait_for_canceled_reports(&mut f, 1).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0]["detail"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("was canceled.")),
        "{notices:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        wait_for_canceled_reports(&mut f, 1).await.len(),
        1,
        "the watch must be reported canceled exactly once"
    );
    assert!(finish_subscriptions(f.home.path()).is_empty());
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_first_turn_start_auto_archives_agent() {
    let Some(_) = require_fake_claude("stop_before_first_turn_start_auto_archives_agent") else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-auto-archive-stop",
        &cwd,
        "interrupt-before-start",
        None,
    );
    create["autoArchive"] = json!(true);
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id = create_agent_with_message(&mut client, "create-auto-archive-stop", create).await;

    // The fake holds the first prompt before its turn starts, so Stop withdraws it
    // instead of interrupting Claude.
    send_prompt(&mut client, "send-first", &id, "held before start").await;
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "running").await;

    send_session_message(
        &mut client,
        json!({
            "type":"cancel_agent_request","requestId":"stop-before-start","agentId":id.as_str()
        }),
    )
    .await;
    bounded(async {
        let mut cancel_seen = false;
        let mut turn_canceled = false;
        while !(cancel_seen && turn_canceled) {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("cancel_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("stop-before-start")
            {
                assert!(
                    message
                        .pointer("/payload/error")
                        .is_some_and(Value::is_null),
                    "{message}"
                );
                cancel_seen = true;
            }
            turn_canceled |= is_stream_event(&message, "turn_canceled");
        }
    })
    .await;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let request_id = "fetch-after-auto-archive";
            send_session_message(
                &mut client,
                json!({
                    "type":"fetch_agent_request",
                    "requestId":request_id,
                    "agentId":id.as_str()
                }),
            )
            .await;
            loop {
                let message = receive_session_message(&mut client).await;
                if message.get("type").and_then(Value::as_str) == Some("fetch_agent_response")
                    && message
                        .pointer("/payload/requestId")
                        .and_then(Value::as_str)
                        == Some(request_id)
                {
                    if message
                        .pointer("/payload/agent/archivedAt")
                        .and_then(Value::as_str)
                        .is_some()
                    {
                        return;
                    }
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("stopping the unstarted first prompt must auto-archive the agent");
    shutdown_cleanly(handle).await;
}

fn finish_subscriptions(home: &std::path::Path) -> Vec<Value> {
    let Ok(data) = std::fs::read(home.join("finish-subscriptions.json")) else {
        return Vec::new();
    };
    serde_json::from_slice(&data).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_queued_start_keeps_notify_on_finish_subscription() {
    let Some(_) =
        require_fake_claude("stop_before_queued_start_keeps_notify_on_finish_subscription")
    else {
        return;
    };
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let target_record = f.cwd.path().join("notify-target-record");
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":f.cwd.path(),"title":"Worker"},
                "env":{
                    "PASEO_FAKE_CLAUDE_SCRIPT":"interrupt-before-start",
                    "PASEO_FAKE_CLAUDE_RECORD_DIR":target_record,
                }
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let id = created["agent"]["id"]
        .as_str()
        .expect("created target agent id")
        .to_owned();

    let sent = f
        .call_tool(
            &caller,
            "send_agent_prompt",
            json!({"agentId":id,"prompt":"queued notify"}),
        )
        .await;
    assert_eq!(sent["isError"], false, "{sent}");
    let message_id = sent["structuredContent"]["messageId"]
        .as_str()
        .expect("queued notifyOnFinish send returns its message id")
        .to_owned();

    // The fake holds the prompt before its turn starts; wait until the dispatch has submitted
    // it and activated the queued finish watch (record_user_message runs after activation).
    wait_for_recorded_user_frames(&target_record, 1).await;
    bounded(async {
        loop {
            let fetched = f
                .client
                .request(
                    json!({
                        "type":"fetch_agent_request","requestId":"fetch-target","agentId":id.as_str()
                    }),
                    "fetch_agent_response",
                )
                .await;
            if fetched.pointer("/agent/status").and_then(Value::as_str) == Some("running") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(finish_subscriptions(f.home.path()).len(), 1);

    let cancel = f
        .client
        .request(
            json!({
                "type":"cancel_agent_request","requestId":"stop-before-start","agentId":id.as_str()
            }),
            "cancel_agent_response",
        )
        .await;
    assert!(cancel["error"].is_null(), "{cancel}");

    // Stop hands the withdrawn row back to the held queue for a later dispatch.
    let database = open_paseo_database(f.home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
    let queue = create_sqlite_agent_message_queue_store(&database);
    bounded(async {
        loop {
            let rows = queue.list_by_recipient(&id).unwrap();
            if rows.len() == 1 && rows[0].state == QueuedMessageState::Queued && rows[0].held {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // The reverted message's finish subscription must survive the withdrawn run's
    // turn_canceled, so no cancel report was sent to its caller.
    let subscriptions = finish_subscriptions(f.home.path());
    assert_eq!(subscriptions.len(), 1, "{subscriptions:?}");
    assert_eq!(
        subscriptions[0]["messageId"].as_str(),
        Some(message_id.as_str()),
        "{subscriptions:?}"
    );

    // Reopening the held queue re-dispatches the message; its surviving subscription reports
    // the real completion.
    let reopen = f
        .client
        .request(
            json!({
                "type":"send_agent_message_request","requestId":"reopen","agentId":id.as_str(),
                "text":"reopen queue"
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(reopen["accepted"], true, "{reopen}");
    let (finished, errored) = timeout(Duration::from_secs(10), async {
        loop {
            let page = f
                .client
                .request(
                    json!({
                        "type":"fetch_agent_timeline_request","agentId":caller.as_str(),
                        "direction":"tail","projection":"projected"
                    }),
                    "fetch_agent_timeline_response",
                )
                .await;
            let items = page["entries"].as_array().cloned().unwrap_or_default();
            let finished = items
                .iter()
                .filter(|entry| entry["item"]["name"] == "agent_finished")
                .count();
            let errored = items
                .iter()
                .filter(|entry| entry["item"]["name"] == "agent_errored")
                .count();
            if finished >= 1 {
                return (finished, errored);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the surviving notifyOnFinish subscription must report the re-dispatched finish");
    assert_eq!(
        (finished, errored),
        (1, 0),
        "only the real completion may be reported to the caller"
    );
    assert!(finish_subscriptions(f.home.path()).is_empty());
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_send_withdraws_queued_successor_and_returns_to_idle() {
    let Some(_) =
        require_fake_claude("interrupting_send_withdraws_queued_successor_and_returns_to_idle")
    else {
        return;
    };
    let (_home, workdir, handle) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let record = workdir.path().join("fake-claude-record");
    let mut create = create_agent_message(
        "create-interrupt-withdraw-queued",
        &cwd,
        "interrupt-late-queued-starts",
        None,
    );
    create["env"]["PASEO_FAKE_CLAUDE_RECORD_DIR"] = json!(record);
    let id =
        create_agent_with_message(&mut client, "create-interrupt-withdraw-queued", create).await;
    let mut watch = QueueWatch::connect(&handle, &workdir, &id).await;

    send_prompt(&mut client, "send-first", &id, "first prompt").await;
    let first_response = receive_send_response(&mut client, "send-first").await;
    assert_eq!(
        first_response["payload"]["accepted"], true,
        "{first_response}"
    );
    wait_for_recorded_user_frames(&record, 1).await;
    wait_for_agent_status(&mut client, &id, "running").await;

    // Queue the second prompt durably and dispatch it with an interrupt while the first turn
    // runs. The fake keeps the first turn active across this interrupt and leaves the second
    // queued unstarted.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "queue-second",
        &id,
        "second prompt",
        Some("second-row"),
        Some("queue"),
    )
    .await;
    let queued = receive_send_response(&mut client, "queue-second").await;
    assert_eq!(queued["payload"]["accepted"], true, "{queued}");
    assert_eq!(queued["payload"]["deliveryStatus"], "queued", "{queued}");
    let promoted = watch
        .client
        .agent_queue_promote(&id, "second-row", ActiveTurnBehavior::Interrupt)
        .await
        .unwrap();
    assert!(
        promoted.promoted && promoted.error.is_null(),
        "{promoted:?}"
    );
    wait_for_recorded_user_frames(&record, 2).await;
    let second_uuid = recorded_user_frames(&record)[1]["uuid"]
        .as_str()
        .expect("second prompt uuid")
        .to_owned();

    // Collect events from the moment the interrupting replacement is sent.
    send_prompt_with_message_id_and_behavior(
        &mut client,
        "send-third",
        &id,
        "third prompt",
        None,
        Some("interrupt"),
    )
    .await;
    wait_for_recorded_user_frames(&record, 3).await;
    let third_uuid = recorded_user_frames(&record)[2]["uuid"]
        .as_str()
        .expect("third prompt uuid")
        .to_owned();
    let mut third_response = None;
    let mut started_turns = Vec::new();
    let mut completed_turns = Vec::new();
    let idle_status = bounded(async {
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some("send-third")
            {
                third_response = Some(message.clone());
            }
            if is_stream_event(&message, "turn_started")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                started_turns.push(turn_id.to_owned());
            }
            if is_stream_event(&message, "turn_completed")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                completed_turns.push(turn_id.to_owned());
            }
            if third_response.is_some()
                && started_turns.contains(&third_uuid)
                && completed_turns.contains(&third_uuid)
            {
                break;
            }
        }
        let request_id = "fetch-after-replacement-completed";
        send_session_message(
            &mut client,
            json!({
                "type":"fetch_agent_request",
                "requestId":request_id,
                "agentId":id.as_str()
            }),
        )
        .await;
        loop {
            let message = receive_session_message(&mut client).await;
            if message.get("type").and_then(Value::as_str) == Some("fetch_agent_response")
                && message
                    .pointer("/payload/requestId")
                    .and_then(Value::as_str)
                    == Some(request_id)
            {
                return message
                    .pointer("/payload/agent/status")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            if is_stream_event(&message, "turn_started")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                started_turns.push(turn_id.to_owned());
            }
            if is_stream_event(&message, "turn_completed")
                && let Some(turn_id) = message
                    .pointer("/payload/event/turnId")
                    .and_then(Value::as_str)
            {
                completed_turns.push(turn_id.to_owned());
            }
        }
    })
    .await;
    assert_eq!(
        idle_status.as_deref(),
        Some("idle"),
        "agent did not return to idle after the replacement: response={third_response:?} started={started_turns:?} completed={completed_turns:?}"
    );
    let third_response = third_response.expect("third prompt response");
    assert_eq!(
        third_response["payload"]["accepted"], true,
        "{third_response}"
    );
    assert!(
        started_turns.contains(&third_uuid),
        "the replacement prompt must start: {started_turns:?}"
    );
    assert!(
        completed_turns.contains(&third_uuid),
        "the replacement prompt must complete: {completed_turns:?}"
    );
    assert!(
        !started_turns.contains(&second_uuid),
        "the withdrawn queued prompt must never start: {started_turns:?}"
    );
    assert!(
        !completed_turns.contains(&second_uuid),
        "the withdrawn queued prompt must never complete: {completed_turns:?}"
    );
    assert_eq!(
        completed_turns.len(),
        1,
        "only the third prompt may complete: {completed_turns:?}"
    );
    let cancelled = recorded_frames(&record)
        .into_iter()
        .filter(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("control_request")
                && frame.pointer("/request/subtype").and_then(Value::as_str)
                    == Some("cancel_async_message")
        })
        .collect::<Vec<_>>();
    assert!(
        cancelled.iter().any(|frame| {
            frame
                .pointer("/request/message_uuid")
                .and_then(Value::as_str)
                == Some(second_uuid.as_str())
        }),
        "the interrupting send must withdraw the queued prompt: {cancelled:?}"
    );
    shutdown_cleanly(handle).await;
}
