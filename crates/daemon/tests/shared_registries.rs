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
            "clientId": "shared-registries-test",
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

async fn fetch_agents(client: &mut ClientWebSocket, request_id: &str) -> Value {
    send_session_message(
        client,
        json!({
            "type": "fetch_agents_request",
            "requestId": request_id,
            "page": {"limit": 20}
        }),
    )
    .await;
    let response = receive_session_type(client, "fetch_agents_response").await;
    let payload = response.get("payload").expect("fetch agents payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some(request_id)
    );
    payload.clone()
}

async fn create_workspace(client: &mut ClientWebSocket, request_id: &str, path: &str) -> Value {
    send_session_message(
        client,
        json!({
            "type": "workspace.create.request",
            "requestId": request_id,
            "source": { "kind": "directory", "path": path },
        }),
    )
    .await;
    let response = receive_session_type(client, "workspace.create.response").await;
    let payload = response
        .get("payload")
        .expect("workspace create response payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some(request_id)
    );
    assert!(
        payload.get("error").is_some_and(Value::is_null),
        "workspace create should not fail: {payload}"
    );
    payload
        .get("workspace")
        .unwrap_or_else(|| {
            panic!("workspace create response should include a workspace: {payload}")
        })
        .clone()
}

fn create_agent_message(request_id: &str, cwd: &str, workspace_id: Option<&str>) -> Value {
    let mut message = json!({
        "type": "agent.create.request",
        "requestId": request_id,
        "config": {
            "provider": "claude",
            "cwd": cwd,
        }
    });
    if let Some(workspace_id) = workspace_id {
        message
            .as_object_mut()
            .expect("create message is an object")
            .insert(
                "workspaceId".to_owned(),
                Value::String(workspace_id.to_owned()),
            );
    }
    message
}

async fn create_agent(
    client: &mut ClientWebSocket,
    request_id: &str,
    cwd: &str,
    workspace_id: Option<&str>,
) -> Value {
    send_session_message(client, create_agent_message(request_id, cwd, workspace_id)).await;
    let response = receive_session_type(client, "agent.create.response").await;
    let payload = response.get("payload").expect("create response payload");
    assert_eq!(
        payload.get("requestId").and_then(Value::as_str),
        Some(request_id)
    );
    assert!(
        payload.get("error").is_some_and(Value::is_null),
        "agent create should not fail: {payload}"
    );
    payload
        .get("agent")
        .unwrap_or_else(|| panic!("create response should include an agent: {payload}"))
        .clone()
}

fn workspace_records(home: &TempDir) -> Vec<Value> {
    let path = home.path().join("projects").join("workspaces.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "workspace registry should exist at {}: {error}",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("workspace registry should be valid JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_service_observes_workspace_created_after_registry_load() {
    let Some(fake) =
        require_fake_claude("agent_service_observes_workspace_created_after_registry_load")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let first_dir = tempfile::tempdir().expect("first temp workspace directory");
    let second_dir = tempfile::tempdir().expect("second temp workspace directory");
    write_fake_claude_config(&home, &fake);
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;

    let initial_directory = fetch_agents(&mut client, "fetch-agents-initial").await;
    assert!(
        initial_directory
            .get("entries")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        "initial agent directory should be empty: {initial_directory}"
    );

    let first_cwd = first_dir.path().to_string_lossy().into_owned();
    let first_agent = create_agent(&mut client, "agent-create-first-cwd", &first_cwd, None).await;
    let first_workspace_id = first_agent
        .get("workspaceId")
        .and_then(Value::as_str)
        .expect("first agent workspace id")
        .to_owned();

    let second_cwd = second_dir.path().to_string_lossy().into_owned();
    let workspace = create_workspace(&mut client, "workspace-create-second", &second_cwd).await;
    let workspace_id = workspace
        .get("id")
        .and_then(Value::as_str)
        .expect("created workspace id")
        .to_owned();
    assert_eq!(
        workspace.get("workspaceDirectory").and_then(Value::as_str),
        Some(second_cwd.as_str())
    );
    assert_ne!(
        workspace_id.as_str(),
        first_workspace_id.as_str(),
        "the two directories should have distinct workspaces"
    );

    let by_id_agent = create_agent(
        &mut client,
        "agent-create-by-workspace-id",
        &second_cwd,
        Some(&workspace_id),
    )
    .await;
    assert_eq!(
        by_id_agent.get("workspaceId").and_then(Value::as_str),
        Some(workspace_id.as_str()),
        "agent.create with the new workspaceId should use that workspace: {by_id_agent}"
    );

    // Upstream `resolvePlacement` creates a fresh workspace when neither `workspaceId` nor a
    // caller agent is given, so this must succeed with a new id. Writing it through the agent
    // service must not drop or refuse the record written by the workspace service.
    let by_cwd_agent = create_agent(&mut client, "agent-create-by-cwd", &second_cwd, None).await;
    let by_cwd_workspace_id = by_cwd_agent
        .get("workspaceId")
        .and_then(Value::as_str)
        .expect("agent created by cwd has a workspace id")
        .to_owned();
    assert_ne!(
        by_cwd_workspace_id, workspace_id,
        "agent.create without workspaceId creates a new workspace like upstream: {by_cwd_agent}"
    );

    let records = workspace_records(&home);
    let record_ids: Vec<&str> = records
        .iter()
        .filter_map(|record| record.get("workspaceId").and_then(Value::as_str))
        .collect();
    for expected in [&first_workspace_id, &workspace_id, &by_cwd_workspace_id] {
        assert!(
            record_ids.contains(&expected.as_str()),
            "workspace registry should contain {expected}: {records:?}"
        );
    }

    shutdown_cleanly(handle).await;
}
