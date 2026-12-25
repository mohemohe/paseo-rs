//! Offline websocket tests for git observation. The fallback poll is much
//! longer than the test timeout, so it cannot mask a missing watcher.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

struct NoClaude;

impl ClaudeUsageBackend for NoClaude {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude request")
    }
}

// The logged-out branch of sidebar_git's fake gh. Its log also lets us
// observe a completed startup snapshot before any client connects.
fn fake_gh(dir: &Path) -> PathBuf {
    let script = dir.join("gh");
    fs::write(&script, "#!/bin/sh\necho \"$@\" >> \"$0.log\"\nexit 1\n").expect("write fake gh");
    let mut permissions = fs::metadata(&script).expect("gh metadata").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&script, permissions).expect("chmod fake gh");
    script
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Repository-local settings so the daemon's own git runs (which see the
/// user's global config) never sign, prompt or run hooks.
fn configure_repo(dir: &Path) {
    for (key, value) in [
        ("user.name", "Paseo Test"),
        ("user.email", "paseo@example.invalid"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
        ("pull.rebase", "false"),
    ] {
        git(dir, &["config", key, value]);
    }
}

fn feature_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    configure_repo(&repo);
    fs::write(repo.join("a.txt"), "1\n2\n3\n").expect("write");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.join("a.txt"), "1\n2\nx\ny\n").expect("write");
    git(&repo, &["commit", "-q", "-am", "change"]);
    fs::canonicalize(&repo).expect("canonical repo")
}

async fn start(home: &TempDir) -> DaemonHandle {
    let integrations = DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: fake_gh(home.path()),
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: "/nonexistent/paseo-tests/glab".into(),
        git_poll_interval: Duration::from_secs(120),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        claude_usage: Arc::new(NoClaude),
    };
    bounded(start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().to_path_buf(),
            listen: "0".to_owned(),
        },
        integrations,
    ))
    .await
    .expect("daemon should start")
}

async fn connect(
    handle: &DaemonHandle,
    modern: bool,
    permissions: Option<Value>,
) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake");
    let mut hello = json!({
        "type": "hello",
        "clientId": uuid::Uuid::new_v4().to_string(),
        "capabilities": {"explicit_event_subscriptions":true},
        "clientType": "cli",
        "protocolVersion": 1,
    });
    if modern {
        hello["capabilities"]["owned_subscriptions"] = json!(true);
    }
    if let Some(permissions) = permissions {
        hello["sessionPermissions"] = permissions;
    }
    send(&mut client, hello).await;
    let info = next_message(&mut client).await;
    assert_eq!(info["type"], "status", "server_info first: {info}");
    client
}

async fn send(client: &mut ClientWebSocket, value: Value) {
    bounded(client.send(Message::text(value.to_string())))
        .await
        .expect("client write");
}

async fn request(client: &mut ClientWebSocket, message: Value) {
    send(client, json!({"type": "session", "message": message})).await;
}

/// The next session message (`{"type": ..., "payload": ...}`).
async fn next_message(client: &mut ClientWebSocket) -> Value {
    loop {
        let frame = bounded(client.next())
            .await
            .expect("websocket closed")
            .expect("websocket read");
        if let Message::Text(text) = frame {
            let value: Value = serde_json::from_str(&text).expect("json frame");
            if value["type"] == "session" {
                return value["message"].clone();
            }
        }
    }
}

/// Skips messages until `predicate` matches one.
async fn wait_for(client: &mut ClientWebSocket, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = timeout(remaining, next_message(client))
            .await
            .expect("expected message did not arrive");
        if predicate(&message) {
            return message;
        }
    }
}

async fn wait_for_response(client: &mut ClientWebSocket, kind: &str, request_id: &str) -> Value {
    wait_for(client, |message| {
        message["type"] == kind && message["payload"]["requestId"] == request_id
    })
    .await["payload"]
        .clone()
}

async fn create_workspace(client: &mut ClientWebSocket, request_id: &str, path: &Path) -> Value {
    request(
        client,
        json!({
            "type": "workspace.create.request",
            "requestId": request_id,
            "source": {"kind": "directory", "path": path.to_string_lossy()},
        }),
    )
    .await;
    let response = wait_for_response(client, "workspace.create.response", request_id).await;
    assert!(response["error"].is_null(), "create failed: {response}");
    response["workspace"].clone()
}

async fn fetch_workspaces(
    client: &mut ClientWebSocket,
    request_id: &str,
    subscribe: bool,
) -> Value {
    let mut message = json!({"type": "fetch_workspaces_request", "requestId": request_id});
    if subscribe {
        message["subscribe"] = json!({});
    }
    request(client, message).await;
    wait_for_response(client, "fetch_workspaces_response", request_id).await
}

async fn shutdown(handle: DaemonHandle) {
    bounded(handle.shutdown()).await.expect("daemon shutdown");
}

async fn subscribe(client: &mut ClientWebSocket) -> Value {
    request(
        client,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "events",
            "events": ["checkout_status_update"],
        }),
    )
    .await;
    wait_for_response(client, "session.events.set_subscription.response", "events").await
}

async fn status(client: &mut ClientWebSocket, dirty: bool) -> Value {
    wait_for(client, |m| {
        m["type"] == "checkout_status_update" && m["payload"]["isDirty"] == dirty
    })
    .await["payload"]
        .clone()
}

async fn assert_no_status(client: &mut ClientWebSocket) {
    let result = timeout(
        Duration::from_millis(500),
        wait_for(client, |m| m["type"] == "checkout_status_update"),
    )
    .await;
    assert!(result.is_err(), "unexpected checkout update: {result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_push_both_updates_before_the_poll() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = feature_repo(root.path());
    let handle = start(&home).await;
    let mut client = connect(&handle, true, None).await;
    create_workspace(&mut client, "create", &repo).await;
    fetch_workspaces(&mut client, "fetch", true).await;
    let subscription = subscribe(&mut client).await;
    let initial = status(&mut client, false).await;
    assert!(subscription["subscriptionId"].is_string());
    assert_eq!(initial["subscriptionId"], subscription["subscriptionId"]);

    for i in 0..20 {
        fs::write(repo.join("a.txt"), format!("edit {i}\n")).unwrap();
    }
    timeout(Duration::from_secs(6), async {
        let (mut checkout, mut workspace) = (false, false);
        while !checkout || !workspace {
            let message = next_message(&mut client).await;
            let payload = &message["payload"];
            if message["type"] == "checkout_status_update" && payload["isDirty"] == true {
                assert_eq!(payload["cwd"], repo.to_str().unwrap());
                assert_eq!(payload["subscriptionId"], subscription["subscriptionId"]);
                checkout = true;
            }
            if message["type"] == "workspace_update"
                && payload["workspace"]["gitRuntime"]["isDirty"] == true
            {
                assert_eq!(payload["kind"], "upsert");
                workspace = true;
            }
        }
    })
    .await
    .expect("watch should deliver both updates well before polling");
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implicit_checkout_status_requires_legacy_and_workspace_read() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = feature_repo(root.path());
    let handle = start(&home).await;
    let mut modern = connect(&handle, true, None).await;
    create_workspace(&mut modern, "create", &repo).await;
    let mut restricted = connect(&handle, false, Some(json!(["daemon.read"]))).await;
    // No explicit subscription or workspace listing starts the observer here.
    let mut legacy = connect(&handle, false, Some(json!(["workspace.read"]))).await;
    let initial = status(&mut legacy, false).await;
    assert_eq!(initial["cwd"], repo.to_str().unwrap());
    assert!(initial.get("subscriptionId").is_none());
    fs::write(repo.join("a.txt"), "legacy\n").unwrap();
    status(&mut legacy, true).await;
    tokio::join!(
        assert_no_status(&mut restricted),
        assert_no_status(&mut modern)
    );

    // The explicit registration can replay the current status. The next
    // change must only arrive once, without an owned-subscription tag.
    subscribe(&mut legacy).await;
    status(&mut legacy, true).await;
    git(&repo, &["restore", "a.txt"]);
    let clean = status(&mut legacy, false).await;
    assert!(clean.get("subscriptionId").is_none());
    assert_no_status(&mut legacy).await;
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_worktree_observes_external_head_and_shared_refs() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = feature_repo(root.path());
    let linked = repo.parent().unwrap().join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    git(&repo, &["branch", "nested/other", "feature"]);
    let handle = start(&home).await;
    let mut owner = connect(&handle, true, None).await;
    create_workspace(&mut owner, "create", &linked).await;
    let mut client = connect(&handle, false, None).await;
    assert_eq!(status(&mut client, false).await["currentBranch"], "linked");

    // Neither operation writes anything under the worktree root.
    git(
        &linked,
        &["symbolic-ref", "HEAD", "refs/heads/nested/other"],
    );
    assert_eq!(
        status(&mut client, false).await["currentBranch"],
        "nested/other"
    );
    git(&repo, &["update-ref", "refs/heads/nested/other", "main"]);
    assert_eq!(
        status(&mut client, true).await["currentBranch"],
        "nested/other"
    );
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_warms_active_checkout_before_first_listing() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = feature_repo(root.path());
    let handle = start(&home).await;
    let mut owner = connect(&handle, true, None).await;
    create_workspace(&mut owner, "create", &repo).await;
    shutdown(handle).await;

    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    fs::write(repo.join("a.txt"), "changed offline\n").unwrap();
    let handle = start(&home).await;
    // Only the second daemon has a forge target. Its fake auth probe follows
    // a completed git snapshot and cannot be caused by the listing below.
    bounded(async {
        while !home.path().join("gh.log").exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    let mut client = connect(&handle, true, None).await;
    let listing = fetch_workspaces(&mut client, "first", false).await;
    let runtime = &listing["entries"][0]["gitRuntime"];
    assert_eq!(runtime["currentBranch"], "feature");
    assert_eq!(runtime["isDirty"], true);
    shutdown(handle).await;
}
