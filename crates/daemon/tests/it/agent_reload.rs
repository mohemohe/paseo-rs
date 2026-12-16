//! Explicit resume and refresh over the daemon WebSocket with the agent_resume fake CLI harness.

use crate::fake_claude;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_core::database::open_paseo_database;
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn write_claude_command_config(home: &Path, command: &Path) {
    let config = json!({
        "agents": {
            "providers": {
                "claude": {
                    "command": [command.to_string_lossy()],
                    "env": {"CLAUDE_CONFIG_DIR":home.join("claude")}
                }
            }
        }
    });
    std::fs::write(home.join("config.json"), config.to_string()).expect("write test daemon config");
}

async fn start_test_daemon(home: &Path) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.to_path_buf(),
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

async fn connect(addr: SocketAddr, modern: bool) -> ClientWebSocket {
    let url = format!("ws://{addr}/ws");
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("websocket handshake should succeed");
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "agent-reload-test",
            "clientType": "cli",
            "protocolVersion": 1,
            "capabilities": { "owned_subscriptions": modern },
        }),
    )
    .await;
    let first = receive_json(&mut client).await;
    assert_eq!(
        first.pointer("/message/type").and_then(Value::as_str),
        Some("status"),
        "first session frame should be server status: {first}"
    );
    client
}

async fn send_session_message(client: &mut ClientWebSocket, message: Value) {
    send_json(client, json!({ "type": "session", "message": message })).await;
}

async fn receive_session_message(client: &mut ClientWebSocket) -> Value {
    loop {
        let root = receive_json(client).await;
        if root.get("type").and_then(Value::as_str) == Some("session")
            && let Some(message) = root.get("message")
        {
            return message.clone();
        }
    }
}

fn is_stream_event(message: &Value, agent_id: &str, event_type: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some("agent_stream")
        && message.pointer("/payload/agentId").and_then(Value::as_str) == Some(agent_id)
        && message
            .pointer("/payload/event/type")
            .and_then(Value::as_str)
            == Some(event_type)
}

fn is_response(message: &Value, message_type: &str, request_id: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some(message_type)
        && message
            .pointer("/payload/requestId")
            .and_then(Value::as_str)
            == Some(request_id)
}

fn recorded_argv(record_dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(record_dir.join("argv.json")).expect("fake recorded argv");
    serde_json::from_str(&text).expect("recorded argv is a JSON string array")
}

fn recorded_user_prompts(record_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(record_dir.join("stdin.jsonl")) else {
        return Vec::new();
    };
    user_prompts_from_stdin(&text)
}

fn user_prompts_from_stdin(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("user"))
        .filter_map(|frame| {
            frame
                .pointer("/message/content/0/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// A flag's value in the SDK's joined `--flag=value` form (or the
/// two-argument form).
fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let joined = format!("{flag}=");
    argv.iter().enumerate().find_map(|(index, arg)| {
        if let Some(value) = arg.strip_prefix(&joined) {
            Some(value)
        } else if arg == flag {
            argv.get(index + 1).map(String::as_str)
        } else {
            None
        }
    })
}

/// Capture the events leading up to the correlated reply, including errors and directory updates.
async fn request(client: &mut ClientWebSocket, body: Value, expected: &str) -> (Value, Vec<Value>) {
    let id = body["requestId"].as_str().unwrap().to_owned();
    send_session_message(client, body).await;
    let mut events = Vec::new();
    loop {
        let message = receive_session_message(client).await;
        if message["payload"]["requestId"] == id {
            assert!(
                is_response(&message, expected, &id),
                "unexpected response: {message}"
            );
            return (message["payload"].clone(), events);
        }
        events.push(message);
    }
}

async fn fetch(client: &mut ClientWebSocket, id: &str) -> Value {
    let (reply, _) = request(
        client,
        json!({
            "type": "fetch_agent_request", "requestId": "fetch", "agentId": id
        }),
        "fetch_agent_response",
    )
    .await;
    reply["agent"].clone()
}

async fn subscribe(client: &mut ClientWebSocket) {
    request(
        client,
        json!({
            "type": "fetch_agents_request", "requestId": "subscribe", "subscribe": {}
        }),
        "fetch_agents_response",
    )
    .await;
}

fn assert_live_update(events: &[Value], id: &str) {
    assert!(
        events.iter().any(|event| event["type"] == "agent_update"
            && event["payload"]["agent"]["id"] == id
            && event["payload"]["agent"]["capabilities"]["supportsStreaming"] == true),
        "{events:?}"
    );
}

async fn prompt(client: &mut ClientWebSocket, id: &str, text: &str, until: &str) {
    let (response, events) = request(
        client,
        json!({
            "type": "send_agent_message_request", "requestId": text, "agentId": id, "text": text
        }),
        "send_agent_message_response",
    )
    .await;
    assert_eq!(response["accepted"], true, "{response}");
    assert!(response.get("errorCode").is_none());
    if !events.iter().any(|event| is_stream_event(event, id, until)) {
        while !is_stream_event(&receive_session_message(client).await, id, until) {}
    }
}

struct Fixture {
    home: TempDir,
    _workdir: TempDir,
    record_dir: PathBuf,
    id: String,
    daemon: DaemonHandle,
    client: ClientWebSocket,
}

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    let path = fake_claude::find().ok();
    if path.is_none() {
        eprintln!(
            "skipping {test_name}: paseo-agent-fake-claude is not present next to the test target directory"
        );
    }
    path
}

impl Fixture {
    async fn new(fake: &Path, script: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let workdir = tempfile::tempdir().unwrap();
        let record_dir = home.path().join("fake-claude-record");
        write_claude_command_config(home.path(), fake);
        let daemon = start_test_daemon(home.path()).await;
        let mut client = connect(daemon.local_addr(), false).await;
        let (created, _) = request(&mut client, json!({
            "type": "agent.create.request", "requestId": "create",
            "config": {"provider": "claude", "cwd": workdir.path()},
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": script, "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir}
        }), "agent.create.response").await;
        let id = created["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_owned();
        Self {
            home,
            _workdir: workdir,
            record_dir,
            id,
            daemon,
            client,
        }
    }

    async fn completed_turn(&mut self) -> String {
        prompt(&mut self.client, &self.id, "first", "turn_completed").await;
        let agent = fetch(&mut self.client, &self.id).await;
        assert!(flag_value(&recorded_argv(&self.record_dir), "--resume").is_none());
        agent["persistence"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn restart(mut self, modern: bool) -> Self {
        drop(self.client);
        shutdown_cleanly(self.daemon).await;
        self.daemon = start_test_daemon(self.home.path()).await;
        self.client = connect(self.daemon.local_addr(), modern).await;
        self
    }

    async fn shutdown(self) {
        drop(self.client);
        shutdown_cleanly(self.daemon).await;
    }

    fn assert_relaunched(&self, session_id: &str) {
        assert_eq!(
            flag_value(&recorded_argv(&self.record_dir), "--resume"),
            Some(session_id)
        );
    }

    fn rows(&self) -> Vec<Value> {
        use paseo_core::timeline::{
            TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend,
        };
        let db = open_paseo_database(self.home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&db)
            .read_rows(&TimelineScope::root(&self.id))
            .unwrap()
            .iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect()
    }

    fn transcript(&self, session: &str, first: impl serde::Serialize, extra: bool) {
        let cwd = self._workdir.path();
        let dir = paseo_agent::claude_project_dir(&self.home.path().join("claude"), cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let rows = self.rows();
        let prompt = rows
            .iter()
            .find(|r| r["item"]["type"] == "user_message")
            .unwrap();
        let id = prompt
            .get("providerMessageId")
            .unwrap_or(&prompt["item"]["messageId"]);
        assert!(id.is_string());
        let mut lines = vec![
            json!({"type":"user","cwd":cwd,"sessionId":session,"uuid":id,"message":{"role":"user","content":first}}),
            json!({"type":"assistant","uuid":"reply","message":{"id":"msg-1","role":"assistant","content":[{"type":"text","text":"replayed output"}]}}),
        ];
        if extra {
            lines.extend([
                json!({"type":"user","uuid":"next","timestamp":"2025-01-01T00:00:00.000Z","message":{"role":"user","content":"second"}}),
                json!({"type":"assistant","uuid":"answer","timestamp":"2025-01-01T00:01:00.000Z","message":{"id":"msg-2","role":"assistant","content":[{"type":"text","text":"done"}]}}),
            ]);
        }
        std::fs::write(
            dir.join(format!("{session}.jsonl")),
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
    }

    fn timeline_size(&self) -> i64 {
        use paseo_core::timeline::{
            TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend,
        };
        let db = open_paseo_database(self.home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&db)
            .head(&TimelineScope::root(self.id.clone()))
            .unwrap()
            .map_or(0, |head| head.size)
    }
}

fn resume(session_id: &str) -> Value {
    json!({"type":"resume_agent_request", "requestId":"resume",
        "handle":{"provider":"claude","sessionId":session_id}, "overrides":{}})
}

fn refresh(id: &str) -> Value {
    json!({"type":"refresh_agent_request", "agentId":id, "requestId":"refresh"})
}

#[tokio::test]
async fn stopped_agent_resumes_by_handle_and_live_resume_keeps_the_process() {
    let Some(fake) =
        require_fake_claude("stopped_agent_resumes_by_handle_and_live_resume_keeps_the_process")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    let session = f.completed_turn().await;
    let mut f = f.restart(true).await;
    let size = f.timeline_size();
    assert!(size > 0);
    subscribe(&mut f.client).await;
    let (reply, events) = request(&mut f.client, resume(&session), "status").await;
    assert_eq!(reply["status"], "agent_resumed");
    assert_eq!(reply["agentId"], f.id);
    assert_eq!(reply["agent"]["id"], f.id);
    assert_eq!(reply["agent"]["capabilities"]["supportsStreaming"], true);
    assert_eq!(reply["agent"]["status"], "idle");
    assert_eq!(reply["timelineSize"], size);
    assert_live_update(&events, &f.id);
    f.assert_relaunched(&session);

    let mut legacy = connect(f.daemon.local_addr(), false).await;
    prompt(&mut legacy, &f.id, "second", "turn_completed").await;
    let (reply, _) = request(&mut legacy, resume(&session), "status").await;
    assert_eq!(reply["status"], "agent_resumed");
    // The fake truncates stdin.jsonl at every launch.
    assert_eq!(recorded_user_prompts(&f.record_dir), ["second"]);
    drop(legacy);
    f.shutdown().await;
}

async fn expect_error(
    client: &mut ClientWebSocket,
    body: Value,
    code: &str,
    error: &str,
    log: &str,
) {
    let (reply, _) = request(client, body.clone(), "rpc_error").await;
    assert_eq!(reply["requestType"], body["type"]);
    assert_eq!(reply["code"], code);
    assert_eq!(reply["error"], error);
    loop {
        let message = receive_session_message(client).await;
        if message["type"] == "activity_log" {
            assert_eq!(message["payload"]["type"], "error");
            assert_eq!(message["payload"]["content"], log);
            break;
        }
    }
}

#[tokio::test]
async fn resume_validation_and_unknown_refresh_have_correlated_errors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(home.path()).await;
    let mut client = connect(daemon.local_addr(), false).await;
    let missing = "Unable to resume agent: missing persistence handle";
    for body in [
        json!({"type":"resume_agent_request","requestId":"null","handle":null}),
        json!({"type":"resume_agent_request","requestId":"missing"}),
    ] {
        expect_error(&mut client, body, "agent_resume_failed", missing, missing).await;
    }
    let mut overrides = resume("unknown");
    overrides["overrides"] = json!({"model":"opus"});
    for (body, error) in [
        (
            resume("unknown"),
            "No stored agent matches Claude session unknown",
        ),
        (overrides, "Resume overrides are not supported"),
    ] {
        expect_error(
            &mut client,
            body,
            "agent_resume_failed",
            error,
            &format!("Failed to resume agent: {error}"),
        )
        .await;
    }
    expect_error(
        &mut client,
        refresh("unknown"),
        "agent_refresh_failed",
        "Agent not found: unknown",
        "Failed to refresh agent: Agent not found: unknown",
    )
    .await;
    drop(client);
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn idle_and_stopped_refresh_reuse_the_saved_session_and_timeline() {
    let Some(fake) =
        require_fake_claude("idle_and_stopped_refresh_reuse_the_saved_session_and_timeline")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    let session = f.completed_turn().await;
    f.transcript(&session, "first", false);
    let original = f.rows();
    let size = f.timeline_size();
    for stopped in [false, true] {
        if stopped {
            f = f.restart(true).await;
        }
        subscribe(&mut f.client).await;
        std::fs::remove_file(f.record_dir.join("argv.json")).unwrap();
        let (reply, events) = request(&mut f.client, refresh(&f.id[..8]), "status").await;
        assert_eq!(
            reply,
            json!({"status":"agent_refreshed", "requestId":"refresh",
            "agentId":f.id, "timelineSize":size})
        );
        assert_eq!(f.rows(), original);
        assert_live_update(&events, &f.id);
        f.assert_relaunched(&session);
        assert_eq!(
            fetch(&mut f.client, &f.id).await["capabilities"]["supportsStreaming"],
            true
        );
    }
    f.shutdown().await;
}

async fn queued_behind_running_turn(fake: &Path) -> (Fixture, String) {
    let mut f = Fixture::new(fake, "interrupt").await;
    prompt(&mut f.client, &f.id, "first", "turn_started").await;
    let (queued, _) = request(
        &mut f.client,
        json!({
            "type":"send_agent_message_request", "requestId":"queue", "agentId":f.id,
            "messageId":"queued", "text":"second", "activeTurnBehavior":"queue"
        }),
        "send_agent_message_response",
    )
    .await;
    assert_eq!(queued["deliveryStatus"], "queued");
    let agent = fetch(&mut f.client, &f.id).await;
    let session = agent["persistence"]["sessionId"].as_str().unwrap();
    (f, session.to_owned())
}

async fn assert_dispatched(mut f: Fixture, events: &[Value]) {
    if !events
        .iter()
        .any(|event| is_stream_event(event, &f.id, "turn_started"))
    {
        while !is_stream_event(
            &receive_session_message(&mut f.client).await,
            &f.id,
            "turn_started",
        ) {}
    }
    assert_eq!(recorded_user_prompts(&f.record_dir), ["second"]);
    f.shutdown().await;
}

#[tokio::test]
async fn explicit_load_dispatches_persisted_queue_after_daemon_restart() {
    let Some(fake) =
        require_fake_claude("explicit_load_dispatches_persisted_queue_after_daemon_restart")
    else {
        return;
    };
    for by_handle in [false, true] {
        let (f, session) = queued_behind_running_turn(&fake).await;
        let mut f = f.restart(false).await;
        let (body, expected) = if by_handle {
            (resume(&session), "agent_resumed")
        } else {
            (refresh(&f.id), "agent_refreshed")
        };
        let (reply, events) = request(&mut f.client, body, "status").await;
        assert_eq!(reply["status"], expected);
        f.assert_relaunched(&session);
        assert_dispatched(f, &events).await;
    }
}

#[tokio::test]
async fn running_refresh_settles_then_dispatches_queued_prompt_on_replacement() {
    let Some(fake) =
        require_fake_claude("running_refresh_settles_then_dispatches_queued_prompt_on_replacement")
    else {
        return;
    };
    let (mut f, session) = queued_behind_running_turn(&fake).await;
    f.transcript(&session, "first", false);
    let (reply, events) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    assert_eq!(reply["agentId"], f.id);
    assert!(
        events
            .iter()
            .any(|event| is_stream_event(event, &f.id, "turn_canceled")),
        "{events:?}"
    );
    f.assert_relaunched(&session);
    let retired = std::fs::read_to_string(f.record_dir.join("stdin-1.jsonl")).unwrap();
    assert_eq!(user_prompts_from_stdin(&retired), ["first"]);
    assert!(
        retired.lines().any(|line| {
            let frame: Value = serde_json::from_str(line).unwrap();
            frame["type"] == "control_request" && frame["request"]["subtype"] == "interrupt"
        }),
        "retiring Claude did not receive an interrupt before relaunch: {retired}"
    );
    assert_dispatched(f, &events).await;
}

#[tokio::test]
async fn stopped_cancel_and_permission_response_do_not_launch_claude() {
    let Some(fake) =
        require_fake_claude("stopped_cancel_and_permission_response_do_not_launch_claude")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    f.completed_turn().await;
    let mut f = f.restart(false).await;
    let (cancel, _) = request(
        &mut f.client,
        json!({
            "type":"cancel_agent_request", "requestId":"cancel", "agentId":f.id
        }),
        "cancel_agent_response",
    )
    .await;
    assert_eq!(cancel["agent"]["id"], f.id);
    assert_eq!(cancel["error"], Value::Null);
    let (error, _) = request(
        &mut f.client,
        json!({
            "type":"agent_permission_response", "agentId":f.id, "requestId":"absent",
            "response":{"behavior":"allow"}
        }),
        "rpc_error",
    )
    .await;
    assert_eq!(
        error["error"],
        "Request failed: no pending permission request with id `absent`"
    );
    assert_eq!(
        fetch(&mut f.client, &f.id).await["capabilities"]["supportsStreaming"],
        false
    );
    assert_eq!(recorded_user_prompts(&f.record_dir), ["first"]);
    f.shutdown().await;
}

#[tokio::test]
async fn stopped_refresh_without_persistence_is_rejected() {
    let Some(fake) = require_fake_claude("stopped_refresh_without_persistence_is_rejected") else {
        return;
    };
    let f = Fixture::new(&fake, "stream").await;
    let mut f = f.restart(false).await;
    let error = format!(
        "Agent {} cannot be refreshed because it lacks persistence",
        f.id
    );
    expect_error(
        &mut f.client,
        refresh(&f.id),
        "agent_refresh_failed",
        &error,
        &format!("Failed to refresh agent: {error}"),
    )
    .await;
    f.shutdown().await;
}

#[tokio::test]
async fn failed_restart_removes_the_dead_actor_and_next_send_resumes() {
    let Some(fake) =
        require_fake_claude("failed_restart_removes_the_dead_actor_and_next_send_resumes")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    let session = f.completed_turn().await;
    // Force the replacement CLI to exit before initialization, after the version probe.
    std::fs::rename(&f.record_dir, f.home.path().join("first-launch")).unwrap();
    std::fs::write(&f.record_dir, "not a directory").unwrap();
    let (reply, _) = request(&mut f.client, refresh(&f.id), "rpc_error").await;
    assert_eq!(reply["code"], "agent_refresh_failed");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .starts_with("Failed to restart Claude session:"),
        "{reply}"
    );
    assert_eq!(
        fetch(&mut f.client, &f.id).await["capabilities"]["supportsStreaming"],
        false
    );
    std::fs::rename(&f.record_dir, f.home.path().join("failed-launch")).unwrap();
    prompt(&mut f.client, &f.id, "retry", "turn_completed").await;
    f.assert_relaunched(&session);
    f.shutdown().await;
}

#[tokio::test]
async fn explicit_resume_reports_the_provider_error_without_the_send_prefix() {
    let Some(fake) =
        require_fake_claude("explicit_resume_reports_the_provider_error_without_the_send_prefix")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    let session = f.completed_turn().await;
    write_claude_command_config(f.home.path(), &f.home.path().join("missing-claude"));
    let mut f = f.restart(false).await;
    let (reply, _) = request(&mut f.client, resume(&session), "rpc_error").await;
    assert_eq!(reply["requestType"], "resume_agent_request");
    assert_eq!(reply["code"], "agent_resume_failed");
    let error = reply["error"].as_str().unwrap();
    assert!(
        error.starts_with("Claude Code CLI is not available"),
        "{error}"
    );
    let log = receive_session_message(&mut f.client).await;
    assert_eq!(log["type"], "activity_log");
    assert_eq!(
        log["payload"]["content"],
        format!("Failed to resume agent: {error}")
    );
    f.shutdown().await;
}

#[tokio::test]
async fn live_refresh_before_first_turn_starts_fresh_with_empty_timeline() {
    let Some(fake) =
        require_fake_claude("live_refresh_before_first_turn_starts_fresh_with_empty_timeline")
    else {
        return;
    };
    let mut f = Fixture::new(&fake, "stream").await;
    std::fs::rename(
        f.record_dir.join("argv.json"),
        f.record_dir.join("initial-argv.json"),
    )
    .unwrap();
    let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert_eq!(reply["timelineSize"], 0);
    assert!(flag_value(&recorded_argv(&f.record_dir), "--resume").is_none());
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_streams_extra_turn_before_reply() {
    let mut f = Fixture::new(&fake_claude::find().expect("fake Claude"), "stream").await;
    let session = f.completed_turn().await;
    f.transcript(&session, "first", true);
    let before = f.rows();
    let mut f = f.restart(true).await;
    let (sub,_) = request(&mut f.client,json!({"type":"agent.timeline.set_subscription.request","requestId":"timeline","agentIds":[f.id]}),"agent.timeline.set_subscription.response").await;
    assert!(sub["subscriptionId"].is_string());
    let (reply, events) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["timelineSize"], before.len() + 2, "{reply}");
    assert!(reply.get("historyDiverged").is_none());
    let rows = f.rows();
    assert_eq!(&rows[..before.len()], before);
    let added = &rows[before.len()..];
    assert_eq!(added[0]["providerMessageId"], "next");
    assert_eq!(added[0]["timestamp"], "2025-01-01T00:00:00.000Z");
    assert_eq!(added[0]["item"]["text"], "second");
    assert_eq!(added[1]["item"]["text"], "done");
    let streamed: Vec<_> = events
        .iter()
        .filter(|e| is_stream_event(e, &f.id, "timeline"))
        .collect();
    assert_eq!(streamed.len(), 2, "{events:?}");
    for (event, row) in streamed.iter().zip(added) {
        let payload = &event["payload"];
        assert_eq!(payload["subscriptionId"], sub["subscriptionId"]);
        assert_eq!(payload["event"]["item"], row["item"]);
        assert_eq!(payload["timestamp"], row["timestamp"]);
        assert_eq!(payload["seq"], row["seq"]);
    }
    let (again, events) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(again, reply);
    assert!(!events.iter().any(|e| is_stream_event(e, &f.id, "timeline")));
    assert_eq!(f.rows(), rows);
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_reports_edited_prompt_without_appending() {
    let mut f = Fixture::new(&fake_claude::find().expect("fake Claude"), "stream").await;
    let session = f.completed_turn().await;
    f.transcript(&session, "edited", true);
    let before = f.rows();
    let (reply, events) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["historyDiverged"], true, "{reply}");
    assert_eq!(reply["timelineSize"], before.len());
    assert_eq!(f.rows(), before);
    assert!(!events.iter().any(|e| is_stream_event(e, &f.id, "timeline")));
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_matches_pasted_attachment_without_changing_display_text() {
    let pasted = "x".repeat(300 * 1024);
    check_attachment_refresh("typed", json!({"attachments":[{"type":"text","mimeType":"text/plain","text":format!(" {pasted} ")}]}), Some(format!("typed\n\n{pasted}"))).await;
}

#[tokio::test]
async fn refresh_matches_reserved_attachment_without_client_id() {
    check_attachment_refresh(
        "quote <paseo-message",
        json!({"attachments":[
            {"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"  old"},
            {"type":"text","mimeType":"text/plain","text":"end "}
        ]}),
        Some("old\n\nquote <paseo-message\n\nend ".into()),
    )
    .await;
}

#[tokio::test]
async fn refresh_matches_notification_and_human() {
    let mut f = Fixture::new(&fake_claude::find().expect("fake Claude"), "stream").await;
    let session = f.completed_turn().await;
    let batch = "done\n\n<paseo-message kind=\"agent-notification\" message-id=\"n\" source-agent-id=\"bot\" event=\"finished\" length=\"4\"/>\nfirst\n\n<paseo-message kind=\"user-message\" message-id=\"h\" length=\"5\"/>";
    f.transcript(&session, batch, true);
    let before = f.rows();
    let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    assert_eq!(f.rows().len(), before.len() + 2);
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_matches_image_only_prompt() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    check_attachment_refresh(
        "",
        json!({"images":[{"data":png,"mimeType":"image/png"}]}),
        None,
    )
    .await;
}

async fn check_attachment_refresh(text: &str, mut body: Value, rendered: Option<String>) {
    let mut f = Fixture::new(&fake_claude::find().expect("fake Claude"), "stream").await;
    body["type"] = json!("send_agent_message_request");
    body["requestId"] = json!("paste");
    body["agentId"] = json!(f.id);
    body["text"] = json!(text);
    let (sent, events) = request(&mut f.client, body, "send_agent_message_response").await;
    assert_eq!(sent["accepted"], true, "{sent}");
    if !events
        .iter()
        .any(|e| is_stream_event(e, &f.id, "turn_completed"))
    {
        while !is_stream_event(
            &receive_session_message(&mut f.client).await,
            &f.id,
            "turn_completed",
        ) {}
    }
    let agent = fetch(&mut f.client, &f.id).await;
    let input = std::fs::read_to_string(f.record_dir.join("stdin.jsonl")).unwrap();
    let frame = input
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["type"] == "user")
        .unwrap();
    f.transcript(
        agent["persistence"]["sessionId"].as_str().unwrap(),
        &frame["message"]["content"],
        false,
    );
    let before = f.rows();
    let row = before
        .iter()
        .find(|r| r["item"]["type"] == "user_message")
        .unwrap();
    assert_eq!(row["item"]["text"], text);
    assert_eq!(row["providerPromptText"].as_str(), rendered.as_deref());
    if text.contains("<paseo-message") {
        let wire = frame["message"]["content"][0]["text"].as_str().unwrap();
        assert!(wire.contains("kind=\"user-message\""));
        let session = agent["persistence"]["sessionId"].as_str().unwrap();
        f.transcript(session, wire.replace("quote", "edits"), false);
        let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
        assert_eq!(reply["historyDiverged"], true);
        assert_eq!(f.rows(), before);
        f.transcript(session, wire, false);
    }
    let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    assert_eq!(f.rows(), before);
    f.transcript(
        agent["persistence"]["sessionId"].as_str().unwrap(),
        &frame["message"]["content"],
        true,
    );
    let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    assert_eq!(f.rows().len(), before.len() + 2);
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_matches_bundled_queue_and_appends_external_turn() {
    check_bundled_refresh(json!({"text":"third"})).await;
}

#[tokio::test]
async fn refresh_matches_mixed_image_text_queue_and_appends_external_turn() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    check_bundled_refresh(json!({"text":"","images":[{"data":png,"mimeType":"image/png"}]})).await;
}

#[tokio::test]
async fn refresh_matches_peer_and_human_in_one_turn() {
    check_bundled_refresh(json!({"text":"third","sourceAgentId":"peer"})).await;
}

async fn check_bundled_refresh(mut third: Value) {
    let (mut f, session) =
        queued_behind_running_turn(&fake_claude::find().expect("fake Claude")).await;
    third["type"] = json!("send_agent_message_request");
    third["requestId"] = json!("third");
    third["agentId"] = json!(f.id);
    third["messageId"] = json!("third");
    third["activeTurnBehavior"] = json!("queue");
    let peer = third.get("sourceAgentId").is_some();
    let mixed = third.get("images").is_some();
    let (sent, _) = request(&mut f.client, third, "send_agent_message_response").await;
    assert_eq!(sent["deliveryStatus"], "queued");
    f.transcript(&session, "first", false);
    let (reply, events) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    if !events
        .iter()
        .any(|e| is_stream_event(e, &f.id, "turn_started"))
    {
        while !is_stream_event(
            &receive_session_message(&mut f.client).await,
            &f.id,
            "turn_started",
        ) {}
    }
    let input = std::fs::read_to_string(f.record_dir.join("stdin.jsonl")).unwrap();
    let frame = input
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["type"] == "user")
        .unwrap();
    let content = &frame["message"]["content"];
    let wire = content[0]["text"].as_str().unwrap();
    assert!(wire.contains("second\n\n<paseo-message kind=\"user-message\" message-id=\"queued\""));
    if mixed {
        assert!(
            content[1]["text"]
                .as_str()
                .unwrap()
                .contains("message-id=\"third\" length=\"0\"")
        );
        assert_eq!(content[2]["type"], "image");
    } else {
        let kind = if peer {
            "agent-message"
        } else {
            "user-message"
        };
        assert!(
            wire.contains(&format!(
                "third\n\n<paseo-message kind=\"{kind}\" message-id=\"third\""
            )),
            "{wire}"
        );
    }
    let rows = f.rows();
    let users: Vec<_> = rows
        .iter()
        .filter(|r| r["item"]["type"] == "user_message")
        .collect();
    if peer {
        assert_eq!(users.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r["item"]["callId"] == "paseo-agent-message:third")
        );
    } else {
        assert_eq!(users.len(), 3);
        assert_eq!(users[1]["providerMessageId"], users[2]["providerMessageId"]);
    }
    let dir = paseo_agent::claude_project_dir(&f.home.path().join("claude"), f._workdir.path());
    let path = dir.join(format!("{session}.jsonl"));
    let mut transcript = std::fs::read_to_string(&path).unwrap();
    for (uuid, content) in [
        (&users[1]["providerMessageId"], content),
        (&json!("external"), &json!("later")),
    ] {
        transcript.push_str(
            &json!({"type":"user","uuid":uuid,"message":{"role":"user","content":content}})
                .to_string(),
        );
        transcript.push('\n');
    }
    std::fs::write(path, transcript).unwrap();
    let (reply, _) = request(&mut f.client, refresh(&f.id), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    assert!(reply.get("historyDiverged").is_none(), "{reply}");
    assert!(
        f.rows()
            .iter()
            .any(|r| r["providerMessageId"] == "external")
    );
    f.shutdown().await;
}
