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

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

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

async fn connect_with_hello(addr: SocketAddr) -> ClientWebSocket {
    let url = format!("ws://{addr}/ws");
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("websocket handshake should succeed");
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "agent-lifecycle-test",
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

async fn receive_session_type(client: &mut ClientWebSocket, expected_type: &str) -> Value {
    for _ in 0..32 {
        let root = receive_json(client).await;
        if root.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let Some(message) = root.get("message") else {
            continue;
        };
        if message.get("type").and_then(Value::as_str) == Some(expected_type) {
            return message.clone();
        }
    }
    panic!("did not receive session message type {expected_type}");
}

fn create_agent_message(request_id: &str, cwd: &str, initial_prompt: Option<&str>) -> Value {
    let mut message = json!({
        "type": "agent.create.request",
        "requestId": request_id,
        "config": {
            "provider": "claude",
            "cwd": cwd,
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
    initial_prompt: Option<&str>,
) -> Value {
    send_session_message(
        client,
        create_agent_message(request_id, cwd, initial_prompt),
    )
    .await;
    let response = receive_session_type(client, "agent.create.response").await;
    let payload = response.get("payload").expect("create response payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some(request_id)
    );
    assert!(
        payload.get("error").is_some_and(Value::is_null),
        "create should not fail: {payload}"
    );
    payload
        .get("agent")
        .unwrap_or_else(|| panic!("create response should include an agent: {payload}"))
        .clone()
}

fn legacy_create_agent_message(request_id: &str, cwd: &str, initial_prompt: Option<&str>) -> Value {
    let mut message = json!({
        "type": "create_agent_request",
        "requestId": request_id,
        "config": {
            "provider": "claude",
            "cwd": cwd,
        }
    });
    if let Some(prompt) = initial_prompt {
        message
            .as_object_mut()
            .expect("legacy create message is an object")
            .insert("initialPrompt".to_owned(), Value::String(prompt.to_owned()));
    }
    message
}

async fn start_fake_daemon() -> (TempDir, TempDir, DaemonHandle, PathBuf) {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let fake = require_fake_claude("agent lifecycle integration test")
        .expect("required after caller checked availability");
    write_fake_claude_config(&home, &fake);
    let handle = start_test_daemon(&home).await;
    (home, workdir, handle, fake)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_agent_with_fake_claude_responds_and_persists_record() {
    let Some(_) = require_fake_claude("create_agent_with_fake_claude_responds_and_persists_record")
    else {
        return;
    };
    let (home, workdir, handle, _) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();

    let agent = create_agent(&mut client, "create-1", &cwd, Some("hello from test")).await;
    let agent_id = agent
        .get("id")
        .and_then(Value::as_str)
        .expect("created agent id")
        .to_owned();
    assert_eq!(
        agent.get("provider").and_then(Value::as_str),
        Some("claude")
    );
    assert_eq!(agent.get("cwd").and_then(Value::as_str), Some(cwd.as_str()));
    assert_eq!(agent.get("status").and_then(Value::as_str), Some("running"));
    assert!(
        agent.get("lastUserMessageAt").is_some_and(Value::is_string),
        "initial prompt should be forwarded before the create response: {agent}"
    );

    let record_path = home
        .path()
        .join("agents")
        .join(paseo_core::agent_storage::project_dir_name_from_cwd(&cwd))
        .join(format!("{agent_id}.json"));
    let record_text = std::fs::read_to_string(&record_path).unwrap_or_else(|error| {
        panic!(
            "persisted agent record should exist at {}: {error}",
            record_path.display()
        )
    });
    let record: Value = serde_json::from_str(&record_text).expect("agent record is valid JSON");
    assert_eq!(
        record.get("id").and_then(Value::as_str),
        Some(agent_id.as_str())
    );
    assert_eq!(
        record.get("provider").and_then(Value::as_str),
        Some("claude")
    );
    assert_eq!(
        record.get("cwd").and_then(Value::as_str),
        Some(cwd.as_str())
    );
    assert!(record.get("workspaceId").and_then(Value::as_str).is_some());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_create_agent_returns_agent_created_status() {
    let Some(_) = require_fake_claude("legacy_create_agent_returns_agent_created_status") else {
        return;
    };
    let (_home, workdir, handle, _) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();

    send_session_message(
        &mut client,
        legacy_create_agent_message("legacy-create-1", &cwd, Some("hello from legacy test")),
    )
    .await;
    let message = receive_session_type(&mut client, "status").await;
    let payload = message
        .get("payload")
        .expect("legacy create status payload");
    assert_eq!(
        payload.get("status").and_then(Value::as_str),
        Some("agent_created"),
        "legacy create should use the upstream success status: {payload}"
    );
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some("legacy-create-1")
    );
    let agent = payload
        .get("agent")
        .unwrap_or_else(|| panic!("agent_created should include an agent: {payload}"));
    assert_eq!(
        payload.get("agentId").and_then(Value::as_str),
        agent.get("id").and_then(Value::as_str)
    );
    assert_eq!(
        payload
            .as_object()
            .expect("status payload is an object")
            .len(),
        4,
        "agent_created should contain exactly the upstream payload fields: {payload}"
    );
    assert_eq!(
        agent.get("provider").and_then(Value::as_str),
        Some("claude")
    );
    assert_eq!(agent.get("cwd").and_then(Value::as_str), Some(cwd.as_str()));
    assert_eq!(agent.get("status").and_then(Value::as_str), Some("running"));
    assert!(
        agent.get("lastUserMessageAt").is_some_and(Value::is_string),
        "initial prompt should be forwarded before the legacy status: {agent}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_agent_resolves_full_id_and_unique_prefix() {
    let Some(_) = require_fake_claude("fetch_agent_resolves_full_id_and_unique_prefix") else {
        return;
    };
    let (_home, workdir, handle, _) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent = create_agent(&mut client, "create-fetch", &cwd, None).await;
    let agent_id = agent
        .get("id")
        .and_then(Value::as_str)
        .expect("created agent id")
        .to_owned();

    for (request_id, identifier) in [
        ("fetch-full", agent_id.clone()),
        ("fetch-prefix", agent_id[..8].to_owned()),
    ] {
        send_session_message(
            &mut client,
            json!({
                "type": "fetch_agent_request",
                "requestId": request_id,
                "agentId": identifier,
            }),
        )
        .await;
        let response = receive_session_type(&mut client, "fetch_agent_response").await;
        let payload = response.get("payload").expect("fetch response payload");
        assert_eq!(
            payload.get("requestId").and_then(Value::as_str),
            Some(request_id)
        );
        assert!(payload.get("error").is_some_and(Value::is_null));
        assert_eq!(
            payload.pointer("/agent/id").and_then(Value::as_str),
            Some(agent_id.as_str()),
            "fetch response should resolve the created agent: {payload}"
        );
        assert!(payload.get("project").is_some_and(Value::is_object));
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_agents_lists_created_agent() {
    let Some(_) = require_fake_claude("fetch_agents_lists_created_agent") else {
        return;
    };
    let (_home, workdir, handle, _) = start_fake_daemon().await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent = create_agent(&mut client, "create-list", &cwd, None).await;
    let agent_id = agent
        .get("id")
        .and_then(Value::as_str)
        .expect("created agent id")
        .to_owned();

    send_session_message(
        &mut client,
        json!({
            "type": "fetch_agents_request",
            "requestId": "list-1",
            "page": {"limit": 20}
        }),
    )
    .await;
    let response = receive_session_type(&mut client, "fetch_agents_response").await;
    let payload = response.get("payload").expect("fetch list payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some("list-1")
    );
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .expect("entries array");
    assert!(
        entries
            .iter()
            .any(|entry| entry.pointer("/agent/id").and_then(Value::as_str)
                == Some(agent_id.as_str())),
        "created agent should appear in the directory: {payload}"
    );
    assert_eq!(
        payload
            .pointer("/pageInfo/hasMore")
            .and_then(Value::as_bool),
        Some(false)
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribed_connection_receives_agent_update_on_create() {
    let Some(_) = require_fake_claude("subscribed_connection_receives_agent_update_on_create")
    else {
        return;
    };
    let (_home, workdir, handle, _) = start_fake_daemon().await;
    let mut subscriber = connect_with_hello(handle.local_addr()).await;
    let mut creator = connect_with_hello(handle.local_addr()).await;

    send_session_message(
        &mut subscriber,
        json!({
            "type": "fetch_agents_request",
            "requestId": "subscribe-initial",
            "subscribe": {},
        }),
    )
    .await;
    let response = receive_session_type(&mut subscriber, "fetch_agents_response").await;
    let payload = response
        .get("payload")
        .expect("subscription response payload");
    let subscription_id = payload
        .get("subscriptionId")
        .and_then(Value::as_str)
        .expect("generated subscription id")
        .to_owned();

    let cwd = workdir.path().to_string_lossy().into_owned();
    let agent = create_agent(&mut creator, "create-subscribed", &cwd, None).await;
    let agent_id = agent
        .get("id")
        .and_then(Value::as_str)
        .expect("created agent id")
        .to_owned();

    let update = receive_session_type(&mut subscriber, "agent_update").await;
    let payload = update.get("payload").expect("agent update payload");
    assert_eq!(payload.get("kind").and_then(Value::as_str), Some("upsert"));
    assert_eq!(
        payload.get("subscriptionId").and_then(Value::as_str),
        Some(subscription_id.as_str())
    );
    assert_eq!(
        payload.pointer("/agent/id").and_then(Value::as_str),
        Some(agent_id.as_str())
    );
    assert!(payload.get("project").is_some_and(Value::is_object));

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_provider_returns_rpc_error() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;

    send_session_message(
        &mut client,
        json!({
            "type": "agent.create.request",
            "requestId": "unsupported-provider",
            "config": {
                "provider": "codex",
                "cwd": workdir.path().to_string_lossy(),
            }
        }),
    )
    .await;
    let response = receive_session_type(&mut client, "rpc_error").await;
    let payload = response.get("payload").expect("rpc error payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some("unsupported-provider")
    );
    assert_eq!(
        payload.get("requestType").and_then(Value::as_str),
        Some("agent.create.request")
    );
    assert_eq!(
        payload.get("error").and_then(Value::as_str),
        Some("provider not supported by paseo-rs MVP")
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_unsupported_provider_returns_agent_create_failed_status() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workdir = tempfile::tempdir().expect("temp agent working directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;

    send_session_message(
        &mut client,
        json!({
            "type": "create_agent_request",
            "requestId": "legacy-unsupported-provider",
            "config": {
                "provider": "codex",
                "cwd": workdir.path().to_string_lossy(),
            }
        }),
    )
    .await;
    let message = receive_session_type(&mut client, "status").await;
    let payload = message
        .get("payload")
        .expect("legacy create failure payload");
    assert_eq!(
        payload.get("status").and_then(Value::as_str),
        Some("agent_create_failed"),
        "legacy create failure should use the upstream failure status: {payload}"
    );
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some("legacy-unsupported-provider")
    );
    assert_eq!(
        payload.get("error").and_then(Value::as_str),
        Some("provider not supported by paseo-rs MVP")
    );
    assert_eq!(
        payload.get("errorCode").and_then(Value::as_str),
        Some("provider_not_supported")
    );
    assert_eq!(
        payload
            .as_object()
            .expect("status payload is an object")
            .len(),
        4,
        "agent_create_failed should contain exactly the upstream payload fields: {payload}"
    );

    shutdown_cleanly(handle).await;
}
