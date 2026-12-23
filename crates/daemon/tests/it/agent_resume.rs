//! Claude launch arguments and resuming stored agents through the daemon, driven by the fake
//! Claude CLI. Every test uses a temporary PASEO_HOME and a port-0 listener.

use crate::fake_claude;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_core::agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, QueuedMessageState, create_sqlite_agent_message_queue_store,
};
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

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    let path = fake_claude::find().ok();
    if path.is_none() {
        eprintln!(
            "skipping {test_name}: paseo-agent-fake-claude is not present next to the test target directory"
        );
    }
    path
}

fn write_claude_command_config(home: &Path, command: &Path) {
    let config = json!({
        "agents": {
            "providers": {
                "claude": {
                    "command": [command.to_string_lossy()]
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

async fn connect(addr: SocketAddr) -> ClientWebSocket {
    let url = format!("ws://{addr}/ws");
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("websocket handshake should succeed");
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "agent-resume-test",
            "clientType": "cli",
            "protocolVersion": 1,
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

async fn create_agent(
    client: &mut ClientWebSocket,
    request_id: &str,
    cwd: &Path,
    record_dir: &Path,
) -> String {
    create_agent_with_script(client, request_id, cwd, record_dir, "stream").await
}

async fn create_agent_with_script(
    client: &mut ClientWebSocket,
    request_id: &str,
    cwd: &Path,
    record_dir: &Path,
    script: &str,
) -> String {
    send_session_message(
        client,
        json!({
            "type": "agent.create.request",
            "requestId": request_id,
            "config": {
                "provider": "claude",
                "cwd": cwd.to_string_lossy(),
            },
            "env": {
                "PASEO_FAKE_CLAUDE_SCRIPT": script,
                "PASEO_FAKE_CLAUDE_B": "2",
                "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.to_string_lossy(),
            }
        }),
    )
    .await;
    loop {
        let message = receive_session_message(client).await;
        if !is_response(&message, "agent.create.response", request_id) {
            continue;
        }
        assert!(
            message
                .pointer("/payload/error")
                .is_some_and(Value::is_null),
            "create should not fail: {message}"
        );
        return message
            .pointer("/payload/agent/id")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("create response should include an agent id: {message}"))
            .to_owned();
    }
}

async fn send_prompt(client: &mut ClientWebSocket, request_id: &str, agent_id: &str, text: &str) {
    send_message(client, request_id, agent_id, text, None, None).await;
}

async fn send_message(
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
        message["messageId"] = json!(message_id);
    }
    if let Some(behavior) = active_turn_behavior {
        message["activeTurnBehavior"] = json!(behavior);
    }
    send_session_message(client, message).await;
}

/// Waits for a send's response, returning it with the activity-log errors reported before it.
async fn receive_send_outcome(
    client: &mut ClientWebSocket,
    request_id: &str,
) -> (Value, Vec<String>) {
    let mut activity = Vec::new();
    loop {
        let message = receive_session_message(client).await;
        if is_response(&message, "send_agent_message_response", request_id) {
            return (message, activity);
        }
        if message.get("type").and_then(Value::as_str) == Some("activity_log")
            && let Some(content) = message.pointer("/payload/content").and_then(Value::as_str)
        {
            activity.push(content.to_owned());
        }
    }
}

/// Sends a prompt and waits for its accepted response and the completed turn, returning the
/// number of streamed assistant timeline items observed.
async fn run_turn(
    client: &mut ClientWebSocket,
    request_id: &str,
    agent_id: &str,
    text: &str,
    message_id: Option<&str>,
) -> usize {
    send_message(client, request_id, agent_id, text, message_id, None).await;
    let mut accepted = false;
    let mut completed = false;
    let mut assistant_items = 0;
    while !(accepted && completed) {
        let message = receive_session_message(client).await;
        if is_response(&message, "send_agent_message_response", request_id) {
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
                    .is_some_and(Value::is_null),
                "send should not fail: {message}"
            );
            accepted = true;
        }
        if is_stream_event(&message, agent_id, "timeline")
            && message
                .pointer("/payload/event/item/type")
                .and_then(Value::as_str)
                == Some("assistant_message")
        {
            assistant_items += 1;
        }
        assert!(
            !is_stream_event(&message, agent_id, "turn_failed"),
            "turn should not fail: {message}"
        );
        completed |= is_stream_event(&message, agent_id, "turn_completed");
    }
    assistant_items
}

async fn fetch_agent(client: &mut ClientWebSocket, request_id: &str, agent_id: &str) -> Value {
    send_session_message(
        client,
        json!({
            "type": "fetch_agent_request",
            "requestId": request_id,
            "agentId": agent_id,
        }),
    )
    .await;
    loop {
        let message = receive_session_message(client).await;
        if is_response(&message, "fetch_agent_response", request_id) {
            return message
                .pointer("/payload/agent")
                .cloned()
                .unwrap_or_else(|| panic!("fetch should return the agent: {message}"));
        }
    }
}

fn recorded_argv(record_dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(record_dir.join("argv.json")).expect("fake recorded argv");
    serde_json::from_str(&text).expect("recorded argv is a JSON string array")
}

fn recorded_user_prompts(record_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(record_dir.join("stdin.jsonl")) else {
        return Vec::new();
    };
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

fn find_agent_record(dir: &Path, agent_id: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = find_agent_record(&path, agent_id) {
                return Some(found);
            }
        } else if path.file_name().and_then(|name| name.to_str())
            == Some(format!("{agent_id}.json").as_str())
        {
            return Some(path);
        }
    }
    None
}

/// Rewrites the fake script in a stopped agent's stored launch env, which drives the fake
/// Claude CLI the next time the agent is loaded.
fn set_stored_fake_script(home: &Path, agent_id: &str, script: &str) {
    let record_path =
        find_agent_record(&home.join("agents"), agent_id).expect("stored agent record");
    let mut record: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).expect("read agent record"))
            .expect("agent record is JSON");
    record["launchEnv"]["PASEO_FAKE_CLAUDE_SCRIPT"] = json!(script);
    std::fs::write(&record_path, record.to_string()).expect("write agent record");
}

struct StoppedAgent {
    home: TempDir,
    _workdir: TempDir,
    record_dir: PathBuf,
    agent_id: String,
    session_id: String,
}

/// Creates an agent, completes one turn (sent with `message_id` when given), and stops the
/// daemon, leaving a stored agent whose Claude session is no longer running.
async fn stopped_agent_with_completed_turn(fake: &Path, message_id: Option<&str>) -> StoppedAgent {
    stopped_agent_with_script(fake, message_id, "stream").await
}

async fn stopped_agent_with_script(
    fake: &Path,
    message_id: Option<&str>,
    script: &str,
) -> StoppedAgent {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let record_dir = home.path().join("fake-claude-record");
    write_claude_command_config(home.path(), fake);

    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    let agent_id =
        create_agent_with_script(&mut client, "create", workdir.path(), &record_dir, script).await;
    run_turn(
        &mut client,
        "send-first",
        &agent_id,
        "first prompt",
        message_id,
    )
    .await;
    let agent = fetch_agent(&mut client, "fetch-first", &agent_id).await;
    let session_id = agent
        .pointer("/persistence/sessionId")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("a completed turn should persist the session: {agent}"))
        .to_owned();
    assert!(
        flag_value(&recorded_argv(&record_dir), "--resume").is_none(),
        "a new agent must not resume a session"
    );
    drop(client);
    shutdown_cleanly(handle).await;

    StoppedAgent {
        home,
        _workdir: workdir,
        record_dir,
        agent_id,
        session_id,
    }
}

async fn change_stopped_mode(client: &mut ClientWebSocket, agent_id: &str) -> Value {
    send_session_message(client, json!({
        "type":"set_agent_mode_request", "requestId":"mode", "agentId":agent_id, "modeId":"acceptEdits"
    })).await;
    let mut activity = None;
    loop {
        let message = receive_session_message(client).await;
        if message["type"] == "activity_log" {
            activity = Some(message["payload"]["content"].clone());
        }
        if is_response(&message, "set_agent_mode_response", "mode") {
            let payload = &message["payload"];
            if payload["accepted"] == false {
                assert_eq!(
                    activity,
                    Some(json!(format!(
                        "Failed to set agent mode: {}",
                        payload["error"].as_str().unwrap()
                    )))
                );
            }
            return payload.clone();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_of_a_stopped_agent_waits_for_its_next_launch() {
    let Some(fake) = require_fake_claude("config_of_a_stopped_agent_waits_for_its_next_launch")
    else {
        return;
    };
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;
    let argv = stopped.record_dir.join("argv.json");
    std::fs::remove_file(&argv).unwrap();
    let handle = start_test_daemon(stopped.home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    let response = change_stopped_mode(&mut client, &stopped.agent_id).await;
    assert_eq!(response["accepted"], true, "{response}");
    assert_eq!(response["notice"], Value::Null, "{response}");
    let agent = fetch_agent(&mut client, "after", &stopped.agent_id).await;
    assert_eq!(agent["currentModeId"], "acceptEdits");
    assert_eq!(agent["runtimeInfo"]["modeId"], "acceptEdits", "{agent}");
    assert!(!argv.exists(), "the change started Claude");
    // Going through a model without fast mode keeps the choice.
    let mut apply = json!({"type":"agent.config.apply.request","requestId":"0","agentId":stopped.agent_id,
        "config":{"modelId":"claude-opus-5-5","options":{"fast_mode":true}}});
    for (id, model) in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-opus-5-5"]
        .into_iter()
        .enumerate()
    {
        apply["requestId"] = json!(id.to_string());
        apply["config"]["modelId"] = json!(model);
        send_session_message(&mut client, apply.clone()).await;
        loop {
            let message = receive_session_message(&mut client).await;
            if is_response(&message, "agent.config.apply.response", &id.to_string()) {
                assert_eq!(message["payload"]["accepted"], true, "{message}");
                break;
            }
        }
        apply["config"].as_object_mut().unwrap().remove("options");
        let agent = fetch_agent(&mut client, "fast", &stopped.agent_id).await;
        assert_eq!(agent["model"], model);
        assert_eq!(agent["options"]["fast_mode"], true, "{agent}");
    }
    assert!(!argv.exists(), "the change started Claude");

    send_session_message(
        &mut client,
        json!({"type":"send_agent_message_request","requestId":"send",
            "agentId":stopped.agent_id,"text":"Continue"}),
    )
    .await;
    loop {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "send_agent_message_response", "send") {
            assert_eq!(message["payload"]["accepted"], true, "{message}");
            break;
        }
    }
    let argv = recorded_argv(&stopped.record_dir);
    assert_eq!(
        flag_value(&argv, "--resume"),
        Some(stopped.session_id.as_str())
    );
    assert_eq!(
        flag_value(&argv, "--permission-mode"),
        Some("acceptEdits"),
        "{argv:?}"
    );
    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_launches_claude_with_partial_messages() {
    let Some(fake) = require_fake_claude("daemon_launches_claude_with_partial_messages") else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let record_dir = home.path().join("fake-claude-record");
    write_claude_command_config(home.path(), &fake);
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    let agent_id = create_agent(&mut client, "create", workdir.path(), &record_dir).await;
    let streamed = run_turn(&mut client, "send", &agent_id, "say hello", None).await;

    let argv = recorded_argv(&record_dir);
    assert!(
        argv.iter().any(|arg| arg == "--include-partial-messages"),
        "the real Claude CLI only streams partial messages with --include-partial-messages: {argv:?}"
    );
    assert!(
        streamed > 0,
        "streamed assistant text should reach the client"
    );

    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_agent_resumes_persisted_claude_session_after_daemon_restart() {
    let Some(fake) =
        require_fake_claude("stopped_agent_resumes_persisted_claude_session_after_daemon_restart")
    else {
        return;
    };
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;

    let handle = start_test_daemon(stopped.home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    let before = fetch_agent(&mut client, "fetch-before", &stopped.agent_id).await;
    assert_ne!(
        before.get("status").and_then(Value::as_str),
        Some("running"),
        "a restarted daemon has no live session for the agent: {before}"
    );

    run_turn(
        &mut client,
        "send-resumed",
        &stopped.agent_id,
        "second prompt",
        None,
    )
    .await;

    let argv = recorded_argv(&stopped.record_dir);
    assert_eq!(
        flag_value(&argv, "--resume"),
        Some(stopped.session_id.as_str()),
        "the daemon should resume the persisted Claude session: {argv:?}"
    );
    assert!(
        argv.iter().any(|arg| arg == "--include-partial-messages"),
        "a resumed session also streams partial messages: {argv:?}"
    );
    assert_eq!(
        recorded_user_prompts(&stopped.record_dir),
        vec!["second prompt".to_owned()],
        "the resumed session receives the new prompt"
    );
    let after = fetch_agent(&mut client, "fetch-after", &stopped.agent_id).await;
    assert_eq!(
        after
            .pointer("/persistence/sessionId")
            .and_then(Value::as_str),
        Some(stopped.session_id.as_str())
    );

    drop(client);
    shutdown_cleanly(handle).await;
}

/// Sends a prompt to a stored agent whose resume fails, and returns the send error and the
/// activity-log entry reported for it.
async fn send_expecting_resume_failure(addr: SocketAddr, agent_id: &str) -> (String, String) {
    let mut client = connect(addr).await;
    send_prompt(&mut client, "send-resume-fails", agent_id, "second prompt").await;
    let mut send_error = None;
    let mut activity = None;
    while send_error.is_none() || activity.is_none() {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "send_agent_message_response", "send-resume-fails") {
            assert_eq!(
                message
                    .pointer("/payload/accepted")
                    .and_then(Value::as_bool),
                Some(false),
                "a failed resume must reject the message: {message}"
            );
            assert_eq!(message["payload"]["errorCode"], "agent_resume_failed");
            send_error = message
                .pointer("/payload/error")
                .and_then(Value::as_str)
                .map(str::to_owned);
            assert!(send_error.is_some(), "send error expected: {message}");
        }
        if message.get("type").and_then(Value::as_str) == Some("activity_log") {
            assert_eq!(
                message.pointer("/payload/type").and_then(Value::as_str),
                Some("error")
            );
            activity = message
                .pointer("/payload/content")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        assert!(
            !is_stream_event(&message, agent_id, "turn_started"),
            "no turn may start when the resume fails: {message}"
        );
    }
    let agent = fetch_agent(&mut client, "fetch-after-failure", agent_id).await;
    assert_ne!(
        agent.get("status").and_then(Value::as_str),
        Some("running"),
        "a failed resume leaves the agent stopped: {agent}"
    );
    drop(client);
    (
        send_error.expect("send error"),
        activity.expect("activity log"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_failure_is_classified_when_claude_cli_is_unavailable() {
    let Some(fake) =
        require_fake_claude("resume_failure_is_classified_when_claude_cli_is_unavailable")
    else {
        return;
    };
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;
    let missing_cli = stopped.home.path().join("missing-claude");
    write_claude_command_config(stopped.home.path(), &missing_cli);

    let handle = start_test_daemon(stopped.home.path()).await;
    let (error, activity) =
        send_expecting_resume_failure(handle.local_addr(), &stopped.agent_id).await;

    assert!(
        error.starts_with("Failed to resume agent: Claude Code CLI is not available"),
        "resume failures are reported distinctly: {error}"
    );
    assert_eq!(activity, format!("Failed to send agent message: {error}"));
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_failure_is_classified_when_claude_exits_during_resume() {
    let Some(fake) =
        require_fake_claude("resume_failure_is_classified_when_claude_exits_during_resume")
    else {
        return;
    };
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;
    // The stored launch env drives the fake on relaunch: make the resumed CLI exit before
    // completing its initialize handshake.
    set_stored_fake_script(stopped.home.path(), &stopped.agent_id, "descendant-exit");
    assert_resume_startup_failure(&stopped).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_startup_error_only_fails_the_resumed_launch() {
    let fake = fake_claude::find().expect("fake Claude");
    let stopped = stopped_agent_with_script(&fake, None, "resume-startup-error").await;
    assert_resume_startup_failure(&stopped).await;
}

async fn assert_resume_startup_failure(stopped: &StoppedAgent) {
    let handle = start_test_daemon(stopped.home.path()).await;
    let (error, activity) =
        send_expecting_resume_failure(handle.local_addr(), &stopped.agent_id).await;

    assert!(
        error.starts_with("Failed to resume agent: Failed to start Claude session:"),
        "resume failures are reported distinctly: {error}"
    );
    assert!(error.contains("code: 7"), "{error}");
    assert_eq!(activity, format!("Failed to send agent message: {error}"));
    let argv = recorded_argv(&stopped.record_dir);
    assert_eq!(
        flag_value(&argv, "--resume"),
        Some(stopped.session_id.as_str()),
        "the failed launch still tried to resume the persisted session: {argv:?}"
    );
    shutdown_cleanly(handle).await;
}

fn assert_accepted(response: &Value) {
    assert_eq!(
        response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(true),
        "send should be accepted: {response}"
    );
    assert!(
        response
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "send should not fail: {response}"
    );
}

fn rejection_error(response: &Value) -> String {
    assert_eq!(
        response
            .pointer("/payload/accepted")
            .and_then(Value::as_bool),
        Some(false),
        "send should be rejected: {response}"
    );
    response
        .pointer("/payload/error")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("a rejected send reports its error: {response}"))
        .to_owned()
}

/// A daemon restarted over a stopped agent whose Claude CLI is no longer available, so any
/// attempt to resume it fails.
async fn restart_without_claude(stopped: &StoppedAgent) -> DaemonHandle {
    write_claude_command_config(
        stopped.home.path(),
        &stopped.home.path().join("missing-claude"),
    );
    start_test_daemon(stopped.home.path()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivered_message_retry_is_answered_from_its_receipt_before_any_resume() {
    let Some(fake) = require_fake_claude(
        "delivered_message_retry_is_answered_from_its_receipt_before_any_resume",
    ) else {
        return;
    };
    let message_id = "delivered-message";
    let stopped = stopped_agent_with_completed_turn(&fake, Some(message_id)).await;
    let handle = restart_without_claude(&stopped).await;
    let mut client = connect(handle.local_addr()).await;

    // The completed receipt answers the retry: nothing is dispatched, so nothing is resumed
    // (a resume would fail here, rejecting the send and logging the failure).
    send_message(
        &mut client,
        "send-retry",
        &stopped.agent_id,
        "first prompt",
        Some(message_id),
        None,
    )
    .await;
    let (retry, activity) = receive_send_outcome(&mut client, "send-retry").await;
    assert_accepted(&retry);
    assert!(
        activity.is_empty(),
        "no resume may be attempted: {activity:?}"
    );

    // Conflicting reuses of the id are rejected from the receipt, not by a failed resume.
    send_message(
        &mut client,
        "send-changed",
        &stopped.agent_id,
        "changed prompt",
        Some(message_id),
        None,
    )
    .await;
    let (changed, activity) = receive_send_outcome(&mut client, "send-changed").await;
    assert_eq!(rejection_error(&changed), "agent_request_key_conflict");
    assert!(
        activity.is_empty(),
        "no resume may be attempted: {activity:?}"
    );

    send_message(
        &mut client,
        "send-queued-reuse",
        &stopped.agent_id,
        "first prompt",
        Some(message_id),
        Some("queue"),
    )
    .await;
    let (queued, activity) = receive_send_outcome(&mut client, "send-queued-reuse").await;
    assert_eq!(rejection_error(&queued), "agent_request_key_conflict");
    assert!(
        activity.is_empty(),
        "no resume may be attempted: {activity:?}"
    );

    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_send_to_an_agent_that_cannot_resume_is_rejected_and_not_left_queued() {
    let Some(fake) = require_fake_claude(
        "queued_send_to_an_agent_that_cannot_resume_is_rejected_and_not_left_queued",
    ) else {
        return;
    };
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;
    let handle = restart_without_claude(&stopped).await;
    let mut client = connect(handle.local_addr()).await;

    send_message(
        &mut client,
        "send-queued",
        &stopped.agent_id,
        "queued prompt",
        Some("queued-message"),
        Some("queue"),
    )
    .await;
    let (response, activity) = receive_send_outcome(&mut client, "send-queued").await;
    let error = rejection_error(&response);
    assert!(
        error.starts_with("Failed to resume agent: Claude Code CLI is not available"),
        "the queued send reports the failed resume: {error}"
    );
    assert_eq!(
        activity,
        vec![format!("Failed to send agent message: {error}")]
    );

    let database = open_paseo_database(stopped.home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA])
        .expect("open the agent queue database");
    let queued = create_sqlite_agent_message_queue_store(&database)
        .list_by_recipient(&stopped.agent_id)
        .expect("list the agent queue");
    assert!(
        queued.is_empty(),
        "a rejected queued send must not stay queued: {queued:?}"
    );
    database.close().expect("close the agent queue database");

    drop(client);
    shutdown_cleanly(handle).await;
}

fn stored_queue(home: &Path, agent_id: &str) -> Vec<(String, QueuedMessageState, bool)> {
    let database = open_paseo_database(home, &[AGENT_MESSAGE_QUEUE_SCHEMA])
        .expect("open the agent queue database");
    let queued = create_sqlite_agent_message_queue_store(&database)
        .list_by_recipient(agent_id)
        .expect("list the agent queue");
    database.close().expect("close the agent queue database");
    queued
        .into_iter()
        .map(|item| (item.id.lossy().to_owned(), item.state, item.held))
        .collect()
}

#[tokio::test]
async fn restart_resumes_only_enabled_unarchived_running_agents_once() {
    let fake = fake_claude::find().expect("fake Claude");
    for (enabled, archived) in [(true, false), (false, false), (true, true)] {
        check_restart(&fake, enabled, archived).await;
    }
}

async fn check_restart(fake: &Path, enabled: bool, archived: bool) {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let record_dir = home.path().join("fake-claude-record");
    let config_path = home.path().join("config.json");
    let mut config = json!({"agents":{"providers":{"claude":{"command":[fake]}}}});
    if enabled {
        config["agents"]["resumeOnStartup"] = json!(true);
        config["agents"]["resumePrompt"] = json!("Continue the interrupted turn.");
    }
    std::fs::write(config_path, config.to_string()).unwrap();

    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    let agent_id = create_agent_with_script(
        &mut client,
        "create",
        workdir.path(),
        &record_dir,
        "interrupt",
    )
    .await;
    send_prompt(&mut client, "send-running", &agent_id, "hold a turn open").await;
    let mut accepted = false;
    let mut started = false;
    while !(accepted && started) {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "send_agent_message_response", "send-running") {
            assert_accepted(&message);
            accepted = true;
        }
        started |= is_stream_event(&message, &agent_id, "turn_started");
    }
    if enabled && !archived {
        send_message(
            &mut client,
            "hold",
            &agent_id,
            "stay queued",
            Some("held"),
            Some("queue"),
        )
        .await;
        assert_accepted(&receive_send_outcome(&mut client, "hold").await.0);
    }
    drop(client);
    shutdown_cleanly(handle).await;
    if enabled && !archived {
        let database = open_paseo_database(home.path(), &[AGENT_MESSAGE_QUEUE_SCHEMA]).unwrap();
        create_sqlite_agent_message_queue_store(&database)
            .mark_held(&agent_id)
            .unwrap();
        database.close().unwrap();
    }
    let path = find_agent_record(&home.path().join("agents"), &agent_id).unwrap();
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
    let mut record = read();
    assert_eq!(record["resumeOnStartup"], enabled);
    if archived {
        record["archivedAt"] = json!("2026-01-01T00:00:00Z");
        std::fs::write(&path, record.to_string()).unwrap();
    }
    set_stored_fake_script(home.path(), &agent_id, "stream");
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    send_session_message(
        &mut client,
        json!({
            "type":"wait_for_finish_request", "requestId":"wait-restart",
            "agentId":agent_id, "timeoutMs":5000
        }),
    )
    .await;
    loop {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "wait_for_finish_response", "wait-restart") {
            assert_eq!(message["payload"]["status"], "idle", "{message}");
            break;
        }
    }
    drop(client);
    shutdown_cleanly(handle).await;
    assert_eq!(read()["resumeOnStartup"], false);
    if enabled && !archived {
        assert_eq!(
            stored_queue(home.path(), &agent_id),
            vec![("held".into(), QueuedMessageState::Queued, true)]
        );
        assert_eq!(
            recorded_user_prompts(&record_dir),
            ["Continue the interrupted turn."]
        );
    } else {
        assert_eq!(recorded_user_prompts(&record_dir), ["hold a turn open"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_message_retry_after_restart_resumes_the_agent_and_dispatches_it_once() {
    let Some(fake) = require_fake_claude(
        "queued_message_retry_after_restart_resumes_the_agent_and_dispatches_it_once",
    ) else {
        return;
    };
    let message_id = "queued-across-restart";
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let record_dir = home.path().join("fake-claude-record");
    write_claude_command_config(home.path(), &fake);

    // The first daemon queues the message behind a turn that never ends, then stops before
    // anything dispatches it.
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    let agent_id = create_agent_with_script(
        &mut client,
        "create",
        workdir.path(),
        &record_dir,
        "interrupt",
    )
    .await;
    send_prompt(&mut client, "send-running", &agent_id, "hold a turn open").await;
    let mut accepted = false;
    let mut started = false;
    while !(accepted && started) {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "send_agent_message_response", "send-running") {
            assert_accepted(&message);
            accepted = true;
        }
        started |= is_stream_event(&message, &agent_id, "turn_started");
    }
    send_message(
        &mut client,
        "send-queued",
        &agent_id,
        "queued prompt",
        Some(message_id),
        Some("queue"),
    )
    .await;
    let (queued, _) = receive_send_outcome(&mut client, "send-queued").await;
    assert_accepted(&queued);
    assert_eq!(
        queued
            .pointer("/payload/deliveryStatus")
            .and_then(Value::as_str),
        Some("queued"),
        "the message waits behind the running turn: {queued}"
    );
    drop(client);
    shutdown_cleanly(handle).await;
    assert_eq!(
        stored_queue(home.path(), &agent_id),
        vec![(message_id.to_owned(), QueuedMessageState::Queued, false)],
        "the stopped daemon leaves the message queued and unheld"
    );

    // The resumed CLI completes its turns.
    set_stored_fake_script(home.path(), &agent_id, "stream");
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    send_message(
        &mut client,
        "send-retry",
        &agent_id,
        "queued prompt",
        Some(message_id),
        Some("queue"),
    )
    .await;
    // The retry is answered from the queue's receipt, and resumes the agent to dispatch it.
    let mut retried = false;
    let mut completed = false;
    while !(retried && completed) {
        let message = receive_session_message(&mut client).await;
        if is_response(&message, "send_agent_message_response", "send-retry") {
            assert_accepted(&message);
            assert_eq!(
                message
                    .pointer("/payload/deliveryStatus")
                    .and_then(Value::as_str),
                Some("queued"),
                "the retry answers with the queue's receipt: {message}"
            );
            assert_eq!(
                message
                    .pointer("/payload/messageId")
                    .and_then(Value::as_str),
                Some(message_id)
            );
            retried = true;
        }
        assert!(
            !is_stream_event(&message, &agent_id, "turn_failed"),
            "the resumed turn should not fail: {message}"
        );
        completed |= is_stream_event(&message, &agent_id, "turn_completed");
    }

    // A later prompt reaches the CLI after the queued one, which was submitted exactly once.
    run_turn(&mut client, "send-later", &agent_id, "later prompt", None).await;
    assert_eq!(
        recorded_user_prompts(&record_dir),
        vec!["queued prompt".to_owned(), "later prompt".to_owned()],
        "the resumed session receives the queued message once"
    );
    assert!(
        stored_queue(home.path(), &agent_id).is_empty(),
        "the delivered message leaves the queue"
    );

    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn missing_resumed_conversation_retires_child_before_next_send() {
    let fake = fake_claude::find().expect("fake Claude");
    let stopped = stopped_agent_with_completed_turn(&fake, None).await;
    let id = &stopped.agent_id;
    set_stored_fake_script(stopped.home.path(), id, "missing-resume");
    let handle = start_test_daemon(stopped.home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    send_prompt(&mut client, "missing", id, "second prompt").await;
    let expected = format!(
        "No conversation found with session ID: {}",
        stopped.session_id
    );
    loop {
        let message = receive_session_message(&mut client).await;
        assert!(
            !is_stream_event(&message, id, "turn_completed"),
            "{message}"
        );
        if is_stream_event(&message, id, "turn_failed") {
            assert_eq!(message["payload"]["event"]["error"], expected);
            break;
        }
    }
    assert_eq!(
        flag_value(&recorded_argv(&stopped.record_dir), "--resume"),
        Some(stopped.session_id.as_str())
    );
    bounded(async {
        while !stopped.record_dir.join("missing-resume-eof").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let agent = fetch_agent(&mut client, "failed", id).await;
    assert!(agent["persistence"].is_null(), "{agent}");
    assert_eq!(agent["lastError"], expected, "{agent}");
    run_turn(&mut client, "fresh", id, "third prompt", None).await;
    assert!(flag_value(&recorded_argv(&stopped.record_dir), "--resume").is_none());
    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn missing_conversation_for_another_id_preserves_the_resumed_session() {
    let fake = fake_claude::find().expect("fake Claude");
    let stopped = stopped_agent_with_script(&fake, None, "missing-resume-mismatch").await;
    let id = &stopped.agent_id;
    let handle = start_test_daemon(stopped.home.path()).await;
    let mut client = connect(handle.local_addr()).await;
    send_prompt(&mut client, "mismatch", id, "second prompt").await;
    loop {
        let message = receive_session_message(&mut client).await;
        assert!(
            !is_stream_event(&message, id, "turn_completed"),
            "{message}"
        );
        if is_stream_event(&message, id, "turn_failed") {
            let other = message["payload"]["event"]["error"]
                .as_str()
                .and_then(|error| error.strip_prefix("No conversation found with session ID: "))
                .expect("missing conversation error");
            assert!(!other.is_empty());
            assert_ne!(other, stopped.session_id);
            break;
        }
    }
    assert_eq!(
        flag_value(&recorded_argv(&stopped.record_dir), "--resume"),
        Some(stopped.session_id.as_str())
    );
    let agent = fetch_agent(&mut client, "failed", id).await;
    assert_eq!(
        agent["persistence"]["sessionId"], stopped.session_id,
        "{agent}"
    );
    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn resume_overlays_request_env_on_current_provider_env() {
    let fake = fake_claude::find().expect("fake Claude");
    let home = tempfile::tempdir().unwrap();
    let workdir = tempfile::tempdir().unwrap();
    let dir = home.path().join("record");
    let mut agent_id = None;
    for a in ["1", "3"] {
        let config = json!({"agents":{"providers":{"claude":{
            "command":[fake], "env":{"PASEO_FAKE_CLAUDE_A":a,"PASEO_FAKE_CLAUDE_B":"default"}
        }}}});
        std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let handle = start_test_daemon(home.path()).await;
        let mut client = connect(handle.local_addr()).await;
        let id = match &agent_id {
            Some(id) => id,
            None => {
                agent_id.insert(create_agent(&mut client, "create", workdir.path(), &dir).await)
            }
        };
        run_turn(&mut client, "send", id, "hello", None).await;
        let env: Value =
            serde_json::from_slice(&std::fs::read(dir.join("env.json")).unwrap()).unwrap();
        assert_eq!(env["PASEO_FAKE_CLAUDE_A"], a);
        assert_eq!(env["PASEO_FAKE_CLAUDE_B"], "2");
        assert_eq!(
            flag_value(&recorded_argv(&dir), "--resume").is_some(),
            a == "3"
        );
        drop(client);
        shutdown_cleanly(handle).await;
    }
}
