//! Worktree-backed sessions through the daemon: `workspace.create.request` worktree sources and
//! agent-create `worktree` targets create a Paseo-owned git worktree under the temporary
//! PASEO_HOME, register it, and launch the fake Claude CLI inside it. Every test uses temporary
//! git repositories, a temporary PASEO_HOME, and a port-0 listener.

use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_core::paths::normalize_path_for_identity;
use paseo_core::workspace_provisioning::derive_short_alphanumeric_hash;
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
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
    fs::write(home.join("config.json"), config.to_string()).expect("write test daemon config");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    fs::write(dir.join("README.md"), "root").expect("write README");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
}

/// Upstream layout: `$PASEO_HOME/worktrees/<hash of the repository root>/<slug>`.
fn expected_worktree_path(home: &Path, repo: &Path, slug: &str) -> String {
    let hash =
        derive_short_alphanumeric_hash(&normalize_path_for_identity(&repo.to_string_lossy()));
    normalize_path_for_identity(
        &home
            .join("worktrees")
            .join(hash)
            .join(slug)
            .to_string_lossy(),
    )
}

fn read_registry(home: &Path, file: &str) -> Vec<Value> {
    let path = home.join("projects").join(file);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).expect("registry is valid JSON"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("failed to read {}: {error}", path.display()),
    }
}

fn worktrees_under(home: &Path) -> Vec<PathBuf> {
    let root = home.join("worktrees");
    let Ok(projects) = fs::read_dir(&root) else {
        return Vec::new();
    };
    projects
        .flat_map(|project| fs::read_dir(project.expect("dir entry").path()).expect("project dir"))
        .map(|entry| entry.expect("dir entry").path())
        .collect()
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
            "clientId": "worktree-sessions-test",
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

fn is_response(message: &Value, message_type: &str, request_id: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some(message_type)
        && message
            .pointer("/payload/requestId")
            .and_then(Value::as_str)
            == Some(request_id)
}

fn is_stream_event(message: &Value, agent_id: &str, event_type: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some("agent_stream")
        && message.pointer("/payload/agentId").and_then(Value::as_str) == Some(agent_id)
        && message
            .pointer("/payload/event/type")
            .and_then(Value::as_str)
            == Some(event_type)
}

/// Waits for the response to `request_id`: either `expected_type` or an `rpc_error`.
async fn receive_response(
    client: &mut ClientWebSocket,
    expected_type: &str,
    request_id: &str,
) -> Value {
    loop {
        let message = receive_session_message(client).await;
        if is_response(&message, expected_type, request_id)
            || is_response(&message, "rpc_error", request_id)
        {
            return message;
        }
    }
}

async fn create_worktree_workspace(
    client: &mut ClientWebSocket,
    request_id: &str,
    source: Value,
) -> Value {
    send_session_message(
        client,
        json!({
            "type": "workspace.create.request",
            "requestId": request_id,
            "source": source,
        }),
    )
    .await;
    receive_response(client, "workspace.create.response", request_id).await
}

/// Sends a prompt and waits until it is accepted and its turn completes.
async fn run_turn(client: &mut ClientWebSocket, request_id: &str, agent_id: &str, text: &str) {
    send_session_message(
        client,
        json!({
            "type": "send_agent_message_request",
            "requestId": request_id,
            "agentId": agent_id,
            "text": text,
        }),
    )
    .await;
    let mut accepted = false;
    let mut completed = false;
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
            accepted = true;
        }
        assert!(
            !is_stream_event(&message, agent_id, "turn_failed"),
            "turn should not fail: {message}"
        );
        completed |= is_stream_event(&message, agent_id, "turn_completed");
    }
}

fn recorded_cwd(record_dir: &Path) -> PathBuf {
    let text = fs::read_to_string(record_dir.join("cwd.txt")).expect("fake recorded cwd");
    fs::canonicalize(text.trim()).expect("recorded cwd exists")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_workspace_hosts_claude_session_in_worktree() {
    let Some(fake_claude) =
        require_fake_claude("worktree_workspace_hosts_claude_session_in_worktree")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    let record_dir = tempfile::tempdir().expect("temp record directory");
    init_git_repo(repo.path());
    write_claude_command_config(home.path(), &fake_claude);
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    let response = create_worktree_workspace(
        &mut client,
        "create-worktree",
        json!({
            "kind": "worktree",
            "cwd": repo.path().to_string_lossy(),
            "worktreeSlug": "feature-x",
        }),
    )
    .await;
    assert_eq!(
        response.get("type").and_then(Value::as_str),
        Some("workspace.create.response"),
        "worktree workspace creation should succeed: {response}"
    );
    let workspace = response
        .pointer("/payload/workspace")
        .cloned()
        .unwrap_or_else(|| panic!("response should carry the workspace: {response}"));
    let expected = expected_worktree_path(home.path(), repo.path(), "feature-x");
    assert_eq!(workspace["workspaceKind"], json!("worktree"));
    assert_eq!(workspace["workspaceDirectory"], json!(expected));
    assert_eq!(workspace["worktreeSlug"], json!("feature-x"));
    assert_eq!(workspace["name"], json!("feature-x"));
    let worktree = PathBuf::from(&expected);
    assert!(worktree.is_dir(), "the worktree directory should exist");
    assert_eq!(git(&worktree, &["branch", "--show-current"]), "feature-x");
    assert_eq!(
        fs::canonicalize(git(&worktree, &["rev-parse", "--git-common-dir"]))
            .expect("common dir exists"),
        fs::canonicalize(repo.path().join(".git")).expect("repo .git exists"),
        "the worktree should belong to the source repository"
    );

    let workspace_id = workspace["id"].as_str().expect("workspace id").to_owned();
    let registry = read_registry(home.path(), "workspaces.json");
    let record = registry
        .iter()
        .find(|record| record["workspaceId"] == json!(workspace_id))
        .unwrap_or_else(|| panic!("registry should hold the workspace: {registry:?}"));
    assert_eq!(record["kind"], json!("worktree"));
    assert_eq!(record["isPaseoOwnedWorktree"], json!(true));
    assert_eq!(record["branch"], json!("feature-x"));
    assert_eq!(record["baseBranch"], json!("refs/heads/main"));
    assert_eq!(record["worktreeRoot"], json!(expected));

    send_session_message(
        &mut client,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "workspaceId": workspace_id,
            "config": {
                "provider": "claude",
                "cwd": repo.path().to_string_lossy(),
            },
            "env": {
                "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.path().to_string_lossy(),
            }
        }),
    )
    .await;
    let created = receive_response(&mut client, "agent.create.response", "create-agent").await;
    assert!(
        created
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "agent create should succeed: {created}"
    );
    let agent_id = created
        .pointer("/payload/agent/id")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("create should return an agent: {created}"))
        .to_owned();
    assert_eq!(
        created.pointer("/payload/agent/cwd"),
        Some(&json!(expected)),
        "the agent should run in the worktree"
    );

    run_turn(&mut client, "turn-1", &agent_id, "hello from the worktree").await;
    assert_eq!(
        recorded_cwd(record_dir.path()),
        fs::canonicalize(&worktree).expect("worktree exists"),
        "the fake Claude CLI should start in the worktree"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_worktree_target_creates_worktree_and_starts_claude_in_it() {
    let Some(fake_claude) =
        require_fake_claude("agent_worktree_target_creates_worktree_and_starts_claude_in_it")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    let record_dir = tempfile::tempdir().expect("temp record directory");
    init_git_repo(repo.path());
    write_claude_command_config(home.path(), &fake_claude);
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    send_session_message(
        &mut client,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "config": {
                "provider": "claude",
                "cwd": repo.path().to_string_lossy(),
            },
            "worktree": { "mode": "branch-off", "newBranch": "agent-branch", "base": "main" },
            "env": {
                "PASEO_FAKE_CLAUDE_RECORD_DIR": record_dir.path().to_string_lossy(),
            }
        }),
    )
    .await;
    let created = receive_response(&mut client, "agent.create.response", "create-agent").await;
    assert!(
        created
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "agent create should succeed: {created}"
    );
    let expected = expected_worktree_path(home.path(), repo.path(), "agent-branch");
    let worktree = PathBuf::from(&expected);
    assert_eq!(
        created.pointer("/payload/agent/cwd"),
        Some(&json!(expected))
    );
    assert_eq!(
        git(&worktree, &["branch", "--show-current"]),
        "agent-branch"
    );
    let agent_id = created
        .pointer("/payload/agent/id")
        .and_then(Value::as_str)
        .expect("agent id")
        .to_owned();

    let workspaces = read_registry(home.path(), "workspaces.json");
    let workspace = workspaces
        .iter()
        .find(|record| record["cwd"] == json!(expected))
        .unwrap_or_else(|| panic!("the agent's worktree workspace is registered: {workspaces:?}"));
    assert_eq!(workspace["kind"], json!("worktree"));
    assert_eq!(workspace["isPaseoOwnedWorktree"], json!(true));

    run_turn(&mut client, "turn-1", &agent_id, "hello").await;
    assert_eq!(
        recorded_cwd(record_dir.path()),
        fs::canonicalize(&worktree).expect("worktree exists")
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_source_outside_git_leaves_no_worktree_or_registry_entry() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plain = tempfile::tempdir().expect("temp non-git directory");
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    let response = create_worktree_workspace(
        &mut client,
        "create-not-git",
        json!({
            "kind": "worktree",
            "cwd": plain.path().to_string_lossy(),
            "worktreeSlug": "feature-x",
        }),
    )
    .await;
    assert_eq!(
        response.get("type").and_then(Value::as_str),
        Some("rpc_error"),
        "a non-git source should fail: {response}"
    );
    assert_eq!(
        response.pointer("/payload/error").and_then(Value::as_str),
        Some("Create worktree requires a git repository")
    );
    assert_eq!(
        response.pointer("/payload/code").and_then(Value::as_str),
        Some("unknown")
    );
    assert!(worktrees_under(home.path()).is_empty());
    assert!(read_registry(home.path(), "workspaces.json").is_empty());
    assert!(read_registry(home.path(), "projects.json").is_empty());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_checkout_branch_rolls_back_without_registry_entry() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    let response = create_worktree_workspace(
        &mut client,
        "create-unknown-branch",
        json!({
            "kind": "worktree",
            "cwd": repo.path().to_string_lossy(),
            "action": "checkout",
            "refName": "does-not-exist",
        }),
    )
    .await;
    assert_eq!(
        response.pointer("/payload/code").and_then(Value::as_str),
        Some("unknown_branch"),
        "checking out a missing branch should fail: {response}"
    );
    assert!(worktrees_under(home.path()).is_empty());
    assert!(read_registry(home.path(), "workspaces.json").is_empty());
    assert_eq!(
        git(repo.path(), &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count(),
        1,
        "only the main checkout should remain registered with git"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_agent_launch_removes_created_worktree() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    write_claude_command_config(home.path(), &home.path().join("missing-claude"));
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    send_session_message(
        &mut client,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "config": {
                "provider": "claude",
                "cwd": repo.path().to_string_lossy(),
            },
            "worktree": { "mode": "branch-off", "newBranch": "doomed" },
        }),
    )
    .await;
    let created = receive_response(&mut client, "agent.create.response", "create-agent").await;
    assert!(
        created
            .pointer("/payload/error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains("Claude")),
        "agent create should fail to launch Claude: {created}"
    );
    let expected = expected_worktree_path(home.path(), repo.path(), "doomed");
    assert!(
        !Path::new(&expected).exists(),
        "the created worktree should be removed"
    );
    assert_eq!(
        git(repo.path(), &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count(),
        1,
        "the removed worktree should be unregistered from git"
    );
    let workspaces = read_registry(home.path(), "workspaces.json");
    assert!(
        workspaces
            .iter()
            .filter(|record| record["cwd"] == json!(expected))
            .all(|record| !record["archivedAt"].is_null()),
        "the worktree workspace should not stay active: {workspaces:?}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn change_request_sources_stay_unsupported() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    let handle = start_test_daemon(home.path()).await;
    let mut client = connect(handle.local_addr()).await;

    let response = create_worktree_workspace(
        &mut client,
        "create-pr",
        json!({
            "kind": "worktree",
            "cwd": repo.path().to_string_lossy(),
            "action": "checkout",
            "checkoutSource": { "kind": "change_request", "number": 7 },
        }),
    )
    .await;
    assert_eq!(
        response.pointer("/payload/code").and_then(Value::as_str),
        Some("mvp_unsupported"),
        "change-request sources should be rejected: {response}"
    );

    send_session_message(
        &mut client,
        json!({
            "type": "agent.create.request",
            "requestId": "create-pr-agent",
            "config": { "provider": "claude", "cwd": repo.path().to_string_lossy() },
            "worktree": { "mode": "checkout-pr", "prNumber": 7 },
        }),
    )
    .await;
    let created = receive_response(&mut client, "agent.create.response", "create-pr-agent").await;
    assert!(
        created
            .pointer("/payload/error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains("not supported by paseo-rs MVP")),
        "pull-request agent worktrees should be rejected: {created}"
    );
    assert!(worktrees_under(home.path()).is_empty());
    assert!(read_registry(home.path(), "workspaces.json").is_empty());

    shutdown_cleanly(handle).await;
}

async fn subscribe(client: &mut ClientWebSocket, message_type: &str, request_id: &str) {
    send_session_message(
        client,
        json!({
            "type": message_type,
            "requestId": request_id,
            "subscribe": {},
        }),
    )
    .await;
    let response_type = message_type.replace("_request", "_response");
    let response = receive_response(client, &response_type, request_id).await;
    assert!(
        response
            .pointer("/payload/subscriptionId")
            .and_then(Value::as_str)
            .is_some(),
        "subscription should be registered: {response}"
    );
}

fn is_upsert(message: &Value, message_type: &str) -> bool {
    message.get("type").and_then(Value::as_str) == Some(message_type)
        && message.pointer("/payload/kind").and_then(Value::as_str) == Some("upsert")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_worktree_target_publishes_workspace_to_other_subscribers() {
    let Some(fake_claude) =
        require_fake_claude("agent_worktree_target_publishes_workspace_to_other_subscribers")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    write_claude_command_config(home.path(), &fake_claude);
    let handle = start_test_daemon(home.path()).await;
    let mut subscriber = connect(handle.local_addr()).await;
    subscribe(&mut subscriber, "fetch_workspaces_request", "workspaces").await;
    subscribe(&mut subscriber, "fetch_agents_request", "agents").await;
    let mut creator = connect(handle.local_addr()).await;

    send_session_message(
        &mut creator,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "config": { "provider": "claude", "cwd": repo.path().to_string_lossy() },
            "worktree": { "mode": "branch-off", "newBranch": "published", "base": "main" },
        }),
    )
    .await;
    let created = receive_response(&mut creator, "agent.create.response", "create-agent").await;
    let agent_id = created
        .pointer("/payload/agent/id")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("agent create should succeed: {created}"))
        .to_owned();
    let expected = expected_worktree_path(home.path(), repo.path(), "published");

    let mut published_workspace = None;
    loop {
        let message = receive_session_message(&mut subscriber).await;
        if is_upsert(&message, "workspace_update") {
            published_workspace = message.pointer("/payload/workspace").cloned();
        }
        if is_upsert(&message, "agent_update")
            && message.pointer("/payload/agent/id").and_then(Value::as_str)
                == Some(agent_id.as_str())
        {
            break;
        }
    }
    let workspace = published_workspace
        .expect("the agent's new workspace reaches subscribers before the agent upsert");
    assert_eq!(workspace["workspaceDirectory"], json!(expected));
    assert_eq!(workspace["workspaceKind"], json!("worktree"));

    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo must run");
    assert!(status.success(), "mkfifo {} failed", path.display());
}

/// A Claude command that runs the fake CLI, but holds a session launch (not the version
/// probe) until the test writes to `release`, after announcing the launch on `started`.
#[cfg(unix)]
fn write_gated_claude(dir: &Path, fake_claude: &Path, started: &Path, release: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
           if [ \"$arg\" = \"--version\" ]; then exec '{fake}' \"$@\"; fi\n\
         done\n\
         printf started > '{started}'\n\
         read release < '{release}'\n\
         exec '{fake}' \"$@\"\n",
        fake = fake_claude.display(),
        started = started.display(),
        release = release.display(),
    );
    let path = dir.join("gated-claude");
    fs::write(&path, script).expect("write gated Claude command");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod gated Claude");
    path
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requester_disconnect_does_not_strand_worktree_agent_creation() {
    let Some(fake_claude) =
        require_fake_claude("requester_disconnect_does_not_strand_worktree_agent_creation")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    let gate = tempfile::tempdir().expect("temp gate directory");
    init_git_repo(repo.path());
    let started = gate.path().join("started");
    let release = gate.path().join("release");
    make_fifo(&started);
    make_fifo(&release);
    let command = write_gated_claude(gate.path(), &fake_claude, &started, &release);
    write_claude_command_config(home.path(), &command);
    let handle = start_test_daemon(home.path()).await;
    let mut subscriber = connect(handle.local_addr()).await;
    subscribe(&mut subscriber, "fetch_agents_request", "agents").await;

    let (launched, wait_launched) = tokio::sync::oneshot::channel();
    let started_path = started.clone();
    std::thread::spawn(move || {
        let _ = launched.send(fs::read_to_string(&started_path));
    });

    let mut requester = connect(handle.local_addr()).await;
    send_session_message(
        &mut requester,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "config": { "provider": "claude", "cwd": repo.path().to_string_lossy() },
            "worktree": { "mode": "branch-off", "newBranch": "survivor", "base": "main" },
        }),
    )
    .await;
    bounded(wait_launched)
        .await
        .expect("launch announcement")
        .expect("read launch announcement");

    // The requester leaves while Claude starts. The server closes the socket only after it
    // has aborted the connection's request tasks.
    bounded(requester.close(None))
        .await
        .expect("close should be sent");
    bounded(async { while let Some(Ok(_)) = requester.next().await {} }).await;

    let release_path = release.clone();
    std::thread::spawn(move || {
        let _ = fs::write(&release_path, "go\n");
    });

    let agent_id = loop {
        let message = receive_session_message(&mut subscriber).await;
        if is_upsert(&message, "agent_update") {
            break message
                .pointer("/payload/agent/id")
                .and_then(Value::as_str)
                .expect("agent id")
                .to_owned();
        }
    };
    let expected = expected_worktree_path(home.path(), repo.path(), "survivor");
    assert!(
        Path::new(&expected).is_dir(),
        "the agent keeps its worktree"
    );
    let workspaces = read_registry(home.path(), "workspaces.json");
    assert!(
        workspaces
            .iter()
            .any(|record| record["cwd"] == json!(expected) && record["archivedAt"].is_null()),
        "the agent's workspace stays active: {workspaces:?}"
    );
    let mut observer = connect(handle.local_addr()).await;
    send_session_message(
        &mut observer,
        json!({
            "type": "fetch_agent_request",
            "requestId": "fetch-survivor",
            "agentId": agent_id,
        }),
    )
    .await;
    let fetched = receive_response(&mut observer, "fetch_agent_response", "fetch-survivor").await;
    assert_eq!(
        fetched.pointer("/payload/agent/cwd"),
        Some(&json!(expected)),
        "the created agent runs in the worktree: {fetched}"
    );

    shutdown_cleanly(handle).await;
}

/// An SSH transport whose first connection announces itself on `started` and then stalls until
/// the test writes to `release`; every connection then fails, so the fetch falls back to the
/// cached remote-tracking ref.
#[cfg(unix)]
fn write_stalled_ssh(dir: &Path, started: &Path, release: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = format!(
        "#!/bin/sh\n\
         if mkdir '{once}' 2>/dev/null; then\n\
           printf started > '{started}'\n\
           read release < '{release}'\n\
         fi\n\
         exit 1\n",
        once = dir.join("stalled-once").display(),
        started = started.display(),
        release = release.display(),
    );
    let path = dir.join("stalled-ssh");
    fs::write(&path, script).expect("write stalled SSH command");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod stalled SSH");
    path
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_worktree_workspace_upsert_precedes_agent_upserts_while_another_creation_fetches() {
    let Some(fake_claude) = require_fake_claude(
        "agent_worktree_workspace_upsert_precedes_agent_upserts_while_another_creation_fetches",
    ) else {
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    let remote_parent = tempfile::tempdir().expect("temp remote-backed repositories");
    let gate = tempfile::tempdir().expect("temp gate directory");
    init_git_repo(repo.path());

    // A second repository whose remote base refresh stalls in the SSH transport, so its
    // `workspace.create.request` holds the workspace operation lock until the test releases it.
    let origin = remote_parent.path().join("origin.git");
    let origin_path = origin.to_string_lossy().into_owned();
    git(
        remote_parent.path(),
        &["init", "-q", "--bare", "-b", "main", &origin_path],
    );
    let stalled_repo = remote_parent.path().join("stalled");
    fs::create_dir(&stalled_repo).expect("create stalled repository");
    init_git_repo(&stalled_repo);
    git(&stalled_repo, &["remote", "add", "origin", &origin_path]);
    git(&stalled_repo, &["push", "-q", "origin", "main"]);
    git(&stalled_repo, &["fetch", "-q", "origin"]);
    git(&stalled_repo, &["remote", "set-head", "origin", "main"]);
    let started = gate.path().join("started");
    let release = gate.path().join("release");
    make_fifo(&started);
    make_fifo(&release);
    let ssh = write_stalled_ssh(gate.path(), &started, &release);
    git(
        &stalled_repo,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://paseo-stalled.invalid/origin.git",
        ],
    );
    git(
        &stalled_repo,
        &["config", "core.sshCommand", &format!("'{}'", ssh.display())],
    );
    git(&stalled_repo, &["config", "ssh.variant", "ssh"]);

    write_claude_command_config(home.path(), &fake_claude);
    let handle = start_test_daemon(home.path()).await;
    let mut subscriber = connect(handle.local_addr()).await;
    subscribe(&mut subscriber, "fetch_workspaces_request", "workspaces").await;
    subscribe(&mut subscriber, "fetch_agents_request", "agents").await;

    let (stalled, wait_stalled) = tokio::sync::oneshot::channel();
    let started_path = started.clone();
    std::thread::spawn(move || {
        let _ = stalled.send(fs::read_to_string(&started_path));
    });
    let mut blocker = connect(handle.local_addr()).await;
    send_session_message(
        &mut blocker,
        json!({
            "type": "workspace.create.request",
            "requestId": "stalled-create",
            "source": {
                "kind": "worktree",
                "cwd": stalled_repo.to_string_lossy(),
                "worktreeSlug": "stalled",
            },
        }),
    )
    .await;
    bounded(wait_stalled)
        .await
        .expect("stall announcement")
        .expect("read stall announcement");

    let agent_id = uuid::Uuid::new_v4().to_string();
    let mut creator = connect(handle.local_addr()).await;
    send_session_message(
        &mut creator,
        json!({
            "type": "agent.create.request",
            "requestId": "create-agent",
            "agentId": agent_id,
            "config": { "provider": "claude", "cwd": repo.path().to_string_lossy() },
            "worktree": { "mode": "branch-off", "newBranch": "ordered", "base": "main" },
            "initialPrompt": "hello",
        }),
    )
    .await;
    let expected = expected_worktree_path(home.path(), repo.path(), "ordered");

    // Every agent upsert, through the end of the initial turn, follows the workspace upsert.
    let mut workspace_published = false;
    loop {
        let message = receive_session_message(&mut subscriber).await;
        if is_upsert(&message, "workspace_update")
            && message.pointer("/payload/workspace/workspaceDirectory") == Some(&json!(expected))
        {
            workspace_published = true;
        }
        if is_upsert(&message, "agent_update")
            && message.pointer("/payload/agent/id").and_then(Value::as_str)
                == Some(agent_id.as_str())
        {
            assert!(
                workspace_published,
                "the agent's workspace must reach subscribers before its agent upserts: {message}"
            );
            if message
                .pointer("/payload/agent/status")
                .and_then(Value::as_str)
                == Some("idle")
            {
                break;
            }
        }
    }
    let created = receive_response(&mut creator, "agent.create.response", "create-agent").await;
    assert!(
        created
            .pointer("/payload/error")
            .is_some_and(Value::is_null),
        "agent create should succeed: {created}"
    );

    let release_path = release.clone();
    std::thread::spawn(move || {
        let _ = fs::write(&release_path, "go\n");
    });
    let stalled_created =
        receive_response(&mut blocker, "workspace.create.response", "stalled-create").await;
    assert_eq!(
        stalled_created.get("type").and_then(Value::as_str),
        Some("workspace.create.response"),
        "the stalled creation falls back to the cached base: {stalled_created}"
    );

    shutdown_cleanly(handle).await;
}
