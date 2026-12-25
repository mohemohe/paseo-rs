//! Sidebar and workspace-header daemon behaviour: live git data in workspace
//! descriptors, `checkout_*` requests, GitHub status through a fake `gh`,
//! `workspace.pin.set`, `project.list` and Claude usage reports through an
//! injected backend. Every test runs against temporary homes and repositories;
//! nothing reaches the network, the real `gh` login or Claude credentials.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

/// A scripted Claude usage backend.
struct FakeClaude {
    credentials: Option<ClaudeCredentials>,
    responses: Mutex<Vec<Result<ClaudeHttpResponse, String>>>,
    fetches: AtomicUsize,
    profiles: Mutex<Vec<Result<ClaudeHttpResponse, String>>>,
    profile_fetches: AtomicUsize,
}

impl FakeClaude {
    fn new(
        credentials: Option<ClaudeCredentials>,
        responses: Vec<Result<ClaudeHttpResponse, String>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            credentials,
            responses: Mutex::new(responses),
            fetches: AtomicUsize::new(0),
            profiles: Mutex::new(Vec::new()),
            profile_fetches: AtomicUsize::new(0),
        })
    }
}

impl ClaudeUsageBackend for FakeClaude {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        self.credentials.clone()
    }

    fn fetch(&self, path: &str, access_token: &str) -> Result<ClaudeHttpResponse, String> {
        assert_eq!(access_token, "test-token");
        let (calls, script) = match path {
            "profile" => (&self.profile_fetches, &self.profiles),
            "usage" => (&self.fetches, &self.responses),
            _ => panic!("unexpected OAuth path {path}"),
        };
        calls.fetch_add(1, Ordering::SeqCst);
        let mut responses = script.lock().expect("responses");
        if responses.is_empty() {
            return Err("no scripted response".to_owned());
        }
        responses.remove(0)
    }
}

fn credentials(expires_at_ms: Option<i64>) -> ClaudeCredentials {
    ClaudeCredentials {
        access_token: "test-token".to_owned(),
        expires_at_ms,
        subscription_type: Some("max".to_owned()),
        rate_limit_tier: Some("default_claude_max_20x".to_owned()),
        account_uuid: Some("acct".to_owned()),
        organization_uuid: Some("org".to_owned()),
        route: r#"{"store":"claude","path":"/fake/.credentials.json"}"#.to_owned(),
    }
}

fn http(status: u16, body: Value) -> Result<ClaudeHttpResponse, String> {
    Ok(ClaudeHttpResponse {
        status,
        retry_after: None,
        body: body.to_string(),
    })
}

fn integrations(gh_program: PathBuf, claude: Arc<dyn ClaudeUsageBackend>) -> DaemonIntegrations {
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program,
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: "/nonexistent/paseo-tests/glab".into(),
        git_poll_interval: Duration::from_millis(200),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        claude_usage: claude,
    }
}

fn no_claude() -> Arc<dyn ClaudeUsageBackend> {
    FakeClaude::new(None, Vec::new())
}

/// Writes an executable `gh` stand-in that logs its arguments.
fn fake_gh(dir: &Path, auth_ok: bool) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let script = dir.join("gh");
    let pr = json!({
        "number": 7,
        "url": "https://github.com/acme/widgets/pull/7",
        "title": "Add widgets",
        "state": "OPEN",
        "isDraft": false,
        "baseRefName": "main",
        "headRefName": "feature",
        "headRefOid": "0000000000000000000000000000000000000000",
        "updatedAt": "2026-12-01T00:00:00Z",
        "mergedAt": null,
        "reviewDecision": "REVIEW_REQUIRED",
        "mergeable": "MERGEABLE",
        "headRepositoryOwner": {"login": "acme"},
        "statusCheckRollup": [
            {"__typename": "CheckRun", "name": "build", "status": "COMPLETED",
             "conclusion": "SUCCESS", "detailsUrl": "https://ci.example/build",
             "startedAt": "2026-12-01T00:00:00Z", "completedAt": "2026-12-01T00:01:30Z"},
            {"__typename": "CheckRun", "name": "lint", "status": "IN_PROGRESS",
             "conclusion": null, "detailsUrl": "https://ci.example/lint"}
        ]
    });
    let data = dir.join("pr.json");
    fs::write(&data, pr.to_string()).unwrap();
    let auth = if auth_ok {
        "exit 0"
    } else {
        "echo 'HTTP 401: Bad credentials' >&2; exit 1"
    };
    let body = format!(
        "#!/bin/sh\necho \"$@\" >> '{log}'\ncase \"$1 $2\" in\n  \"api --hostname\"|\"issue list\"|\"pr list\") {auth} ;;\n  \"pr view\") cat '{data}'\n  exit 0 ;;\n  \"repo view\") echo '{{\"owner\":{{\"login\":\"acme\"}},\"name\":\"widgets\",\"parent\":null,\"defaultBranchRef\":{{\"name\":\"main\"}}}}'; exit 0 ;;\n  *) echo \"unexpected gh $*\" >&2; exit 1 ;;\nesac\n",
        log = log.display(),
        data = data.display(),
    );
    fs::write(&script, body).expect("write fake gh");
    let mut permissions = fs::metadata(&script).expect("gh metadata").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&script, permissions).expect("chmod fake gh");
    (script, log)
}

// ---------------------------------------------------------------------------
// Git fixtures
// ---------------------------------------------------------------------------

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

/// `main` with one commit, then `feature` checked out with one more commit
/// (+2 −1 lines) and an untracked four-line file plus an untracked binary.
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
    fs::write(repo.join("notes.txt"), "a\nb\nc\nd\n").expect("write");
    fs::write(repo.join("blob.bin"), b"\0\x01\x02binary").expect("write");
    fs::canonicalize(&repo).expect("canonical repo")
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

async fn start(home: &TempDir, integrations: DaemonIntegrations) -> DaemonHandle {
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

async fn connect(handle: &DaemonHandle) -> ClientWebSocket {
    connect_with_info(handle).await.0
}

/// A connected session and the `server_info` status it received first.
async fn connect_with_info(handle: &DaemonHandle) -> (ClientWebSocket, Value) {
    connect_as(handle, None).await
}

/// A session whose hello limits it to `permissions` when given.
async fn connect_as(handle: &DaemonHandle, permissions: Option<Value>) -> (ClientWebSocket, Value) {
    let url = format!("ws://{}/ws", handle.local_addr());
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake");
    let mut hello = json!({
        "type": "hello",
        "clientId": "sidebar-git-test",
        "clientType": "cli",
        "protocolVersion": 1,
    });
    if let Some(permissions) = permissions {
        hello["sessionPermissions"] = permissions;
    }
    send(&mut client, hello).await;
    let info = next_message(&mut client).await;
    assert_eq!(info["type"], "status", "server_info first: {info}");
    (client, info)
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

/// Wire counts are JSON numbers; compare them by value.
fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("expected a number, got {value}"))
}

fn ahead_behind(value: &Value) -> (f64, f64) {
    (number(&value["ahead"]), number(&value["behind"]))
}

async fn shutdown(handle: DaemonHandle) {
    bounded(handle.shutdown()).await.expect("daemon shutdown");
}

// ---------------------------------------------------------------------------
// Git runtime in descriptors
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_descriptors_carry_branch_dirty_ahead_and_diff_stat() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;

    let created = create_workspace(&mut client, "create", &repo).await;
    assert_eq!(created["workspaceKind"], "local_checkout");

    // A busy machine can answer before it has read git.
    let listing = timeout(Duration::from_secs(20), async {
        loop {
            let listing = fetch_workspaces(&mut client, "fetch", false).await;
            if listing["entries"][0]["gitRuntime"].is_object() {
                return listing;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the listing never carried git data");
    let entry = &listing["entries"][0];
    assert_eq!(entry["name"], "feature");
    assert_eq!(entry["branch"], "feature");
    // +2 −1 committed against main, +4 from the untracked text file; the
    // untracked binary is skipped like upstream.
    assert_eq!(number(&entry["diffStat"]["additions"]), 6.0, "{entry}");
    assert_eq!(number(&entry["diffStat"]["deletions"]), 1.0);
    let runtime = &entry["gitRuntime"];
    assert_eq!(runtime["currentBranch"], "feature");
    assert_eq!(runtime["isDirty"], true);
    assert_eq!(runtime["remoteUrl"], Value::Null);
    assert_eq!(runtime["isPaseoOwnedWorktree"], false);
    assert_eq!(ahead_behind(&runtime["aheadBehind"]), (1.0, 0.0));
    assert_eq!(runtime["aheadOfOrigin"], Value::Null);
    // No remote: no forge, so `gh` is never asked.
    assert_eq!(entry["githubRuntime"]["featuresEnabled"], false);
    assert_eq!(entry["githubRuntime"]["pullRequest"], Value::Null);
    assert!(entry.get("forge").is_none(), "{entry}");

    // A plain directory gets no git data.
    let plain = root.path().join("plain");
    fs::create_dir_all(&plain).expect("plain dir");
    let plain_workspace = create_workspace(&mut client, "create-plain", &plain).await;
    assert_eq!(plain_workspace["workspaceKind"], "directory");
    assert!(plain_workspace.get("gitRuntime").is_none());
    assert_eq!(plain_workspace["diffStat"], Value::Null);

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsubscribed_listings_refresh_after_external_branch_switch() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    create_workspace(&mut client, "create", &repo).await;
    let initial = fetch_workspaces(&mut client, "initial", false).await;
    assert_eq!(initial["entries"][0]["branch"], "feature");

    git(&repo, &["switch", "-c", "switched"]);
    // Allow the 15-second snapshot TTL plus time for the background read.
    timeout(Duration::from_secs(25), async {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let listing = fetch_workspaces(&mut client, "poll", false).await;
            let entry = &listing["entries"][0];
            if entry["branch"] == "switched" {
                assert_eq!(entry["gitRuntime"]["currentBranch"], "switched");
                break;
            }
        }
    })
    .await
    .expect("unsubscribed listings kept returning the old branch");
    shutdown(handle).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_listing_returns_before_git_and_then_receives_upsert() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = feature_repo(root.path());
    let offline = || integrations(home.path().join("no-gh"), no_claude());
    let handle = start(&home, offline()).await;
    let mut client = connect(&handle).await;
    let created = create_workspace(&mut client, "create", &repo).await;
    drop(client);
    shutdown(handle).await;

    // Restart with a cold cache and hold startup prewarming inside Git status.
    let hook = repo.join(".git/pause-status");
    fs::write(
        &hook,
        r#"#!/bin/sh
touch "$0.entered"
i=0
while [ ! -e "$0.release" ] && [ "$i" -lt 200 ]; do
    sleep 0.05
    i=$((i+1))
done
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    let handle = start(&home, offline()).await;
    let mut client = connect(&handle).await;
    bounded(async {
        while !hook.with_extension("entered").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    // Stay below the old 1.5 s fetch budget even when Git remains blocked.
    let listing = timeout(
        Duration::from_secs(1),
        fetch_workspaces(&mut client, "cold", true),
    )
    .await;
    fs::write(hook.with_extension("release"), "").unwrap();
    let listing = listing.expect("listing waited for Git");
    let entry = &listing["entries"][0];
    assert_eq!(entry["id"], created["id"]);
    assert!(entry.get("gitRuntime").is_none(), "{entry}");
    assert_eq!(entry.get("diffStat"), Some(&Value::Null));

    let update = wait_for(&mut client, |message| {
        let payload = &message["payload"];
        message["type"] == "workspace_update"
            && payload["kind"] == "upsert"
            && payload["workspace"]["id"] == created["id"]
            && payload["workspace"]["gitRuntime"]["currentBranch"] == "feature"
    })
    .await;
    assert_eq!(
        number(&update["payload"]["workspace"]["diffStat"]["additions"]),
        6.0
    );
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_checkouts_push_workspace_updates_and_checkout_status_updates() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    create_workspace(&mut client, "create", &repo).await;
    fetch_workspaces(&mut client, "fetch", true).await;
    request(
        &mut client,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "events",
            "events": ["checkout_status_update"],
        }),
    )
    .await;
    let cwd = repo.to_string_lossy().into_owned();
    let status = wait_for(&mut client, |message| {
        message["type"] == "checkout_status_update" && message["payload"]["cwd"] == cwd.as_str()
    })
    .await["payload"]
        .clone();
    assert_eq!(status["requestId"], format!("subscription:{cwd}"));
    assert_eq!(status["isGit"], true);
    assert_eq!(status["currentBranch"], "feature");
    assert_eq!(status["baseRef"], "main");
    assert_eq!(status["prStatus"]["status"], Value::Null);

    // Editing the checkout reaches subscribers without any request.
    fs::write(repo.join("more.txt"), "1\n2\n").expect("write");
    let update = wait_for(&mut client, |message| {
        message["type"] == "workspace_update"
            && message["payload"]["workspace"]["diffStat"]["additions"].as_f64() == Some(8.0)
    })
    .await;
    assert_eq!(update["payload"]["kind"], "upsert");
    // Editing a file whose status line stays the same is noticed too.
    fs::write(repo.join("more.txt"), "1\n2\n3\n").expect("write");
    wait_for(&mut client, |message| {
        message["type"] == "workspace_update"
            && message["payload"]["workspace"]["diffStat"]["additions"].as_f64() == Some(9.0)
    })
    .await;

    // Switching branches renames an untitled workspace and changes the
    // checkout status (an edit alone does not, and identical statuses are not
    // repeated). The two pushes may arrive in either order.
    git(&repo, &["checkout", "-q", "-b", "renamed"]);
    let (mut renamed, mut status) = (None, None);
    while renamed.is_none() || status.is_none() {
        let message = wait_for(&mut client, |message| {
            (message["type"] == "workspace_update"
                && message["payload"]["workspace"]["branch"] == "renamed")
                || (message["type"] == "checkout_status_update"
                    && message["payload"]["currentBranch"] == "renamed")
        })
        .await;
        if message["type"] == "workspace_update" {
            renamed = Some(message);
        } else {
            status = Some(message);
        }
    }
    let renamed = renamed.expect("workspace upsert");
    assert_eq!(renamed["payload"]["workspace"]["name"], "renamed");
    let status = status.expect("checkout status update");
    assert_eq!(status["payload"]["cwd"], cwd.as_str());

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_status_updates_need_workspace_read() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut owner = connect(&handle).await;
    create_workspace(&mut owner, "create", &repo).await;
    let (mut daemon_reader, _) = connect_as(&handle, Some(json!(["daemon.read"]))).await;
    let subscribe = json!({
        "type": "session.events.set_subscription.request",
        "requestId": "events",
        "events": ["checkout_status_update"],
    });
    request(&mut daemon_reader, subscribe.clone()).await;
    wait_for_response(
        &mut daemon_reader,
        "session.events.set_subscription.response",
        "events",
    )
    .await;
    request(&mut owner, subscribe).await;
    let cwd = repo.to_string_lossy().into_owned();
    wait_for(&mut owner, |message| {
        message["type"] == "checkout_status_update" && message["payload"]["cwd"] == cwd.as_str()
    })
    .await;
    // The owner got the status; the daemon.read-only session never does
    // (upstream `checkout_status_update` requires `workspace.read`).
    let leaked = timeout(Duration::from_secs(1), async {
        loop {
            if next_message(&mut daemon_reader).await["type"] == "checkout_status_update" {
                return;
            }
        }
    })
    .await;
    assert!(
        leaked.is_err(),
        "a daemon.read-only session got checkout status"
    );

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_stops_matching_the_filter_is_removed_from_the_subscriber() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    let created = create_workspace(&mut client, "create", &repo).await;
    let workspace_id = created["id"].as_str().expect("id").to_owned();
    request(
        &mut client,
        json!({
            "type": "fetch_workspaces_request",
            "requestId": "fetch",
            "subscribe": {},
            "filter": {"query": "feature"},
        }),
    )
    .await;
    let listing = wait_for_response(&mut client, "fetch_workspaces_response", "fetch").await;
    assert_eq!(
        listing["entries"][0]["id"],
        workspace_id.as_str(),
        "{listing}"
    );

    // The untitled workspace is renamed after the branch and no longer
    // matches the query: the subscriber is told to drop it.
    git(&repo, &["checkout", "-q", "-b", "other"]);
    let removed = wait_for(&mut client, |message| {
        message["type"] == "workspace_update" && message["payload"]["kind"] == "remove"
    })
    .await;
    assert_eq!(removed["payload"]["id"], workspace_id.as_str());
    assert_eq!(
        removed["payload"]["subscriptionId"],
        listing["subscriptionId"]
    );

    // Matching again shows it again.
    git(&repo, &["checkout", "-q", "feature"]);
    let shown = wait_for(&mut client, |message| {
        message["type"] == "workspace_update" && message["payload"]["kind"] == "upsert"
    })
    .await;
    assert_eq!(shown["payload"]["workspace"]["id"], workspace_id.as_str());

    shutdown(handle).await;
}

// ---------------------------------------------------------------------------
// checkout_* requests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_status_reports_git_and_non_git_directories() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;

    let cwd = repo.to_string_lossy().into_owned();
    request(
        &mut client,
        json!({"type": "checkout_status_request", "requestId": "status", "cwd": cwd}),
    )
    .await;
    let status = wait_for_response(&mut client, "checkout_status_response", "status").await;
    assert_eq!(status["isGit"], true);
    assert_eq!(status["repoRoot"], cwd.as_str());
    assert_eq!(status["currentBranch"], "feature");
    assert_eq!(status["isDirty"], true);
    assert_eq!(status["baseRef"], "main");
    assert_eq!(status["comparisonBaseRef"], "refs/heads/main");
    assert_eq!(ahead_behind(&status["aheadBehind"]), (1.0, 0.0));
    assert_eq!(status["upstreamState"], "none");
    assert_eq!(status["hasRemote"], false);
    assert_eq!(status["error"], Value::Null);
    assert_eq!(status["worktreeRelativeCwd"], "");

    #[cfg(unix)]
    {
        fs::create_dir_all(repo.join("packages/app")).expect("package");
        // Even one inside the repository.
        let link = repo.join("link");
        std::os::unix::fs::symlink(repo.join("packages/app"), &link).expect("link");
        request(
            &mut client,
            json!({"type": "checkout_status_request", "requestId": "link", "cwd": link.to_string_lossy()}),
        )
        .await;
        let linked = wait_for_response(&mut client, "checkout_status_response", "link").await;
        assert_eq!(linked["worktreeRelativeCwd"], "packages/app");
    }

    let plain = root.path().join("plain");
    fs::create_dir_all(&plain).expect("plain");
    request(
        &mut client,
        json!({"type": "checkout_status_request", "requestId": "plain", "cwd": plain.to_string_lossy()}),
    )
    .await;
    let plain_status = wait_for_response(&mut client, "checkout_status_response", "plain").await;
    assert_eq!(plain_status["isGit"], false);
    assert_eq!(plain_status["repoRoot"], Value::Null);
    assert_eq!(plain_status["worktreeRelativeCwd"], Value::Null);
    assert_eq!(plain_status["error"], Value::Null);

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_commit_push_and_pull_follow_upstream_semantics() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let repo = feature_repo(root.path());
    let remote = root.path().join("remote.git");
    git(
        root.path(),
        &["init", "-q", "--bare", remote.to_str().expect("utf8")],
    );
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    let cwd = repo.to_string_lossy().into_owned();

    // Without an origin, Push refuses like upstream.
    request(
        &mut client,
        json!({"type": "checkout_push_request", "requestId": "push-0", "cwd": cwd}),
    )
    .await;
    let refused = wait_for_response(&mut client, "checkout_push_response", "push-0").await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["error"]["code"], "UNKNOWN");
    assert_eq!(
        refused["error"]["message"],
        "Remote 'origin' is not configured."
    );

    // Commit everything with the given message.
    request(
        &mut client,
        json!({"type": "checkout_commit_request", "requestId": "commit", "cwd": cwd,
               "message": "  Add notes  ", "addAll": true}),
    )
    .await;
    let committed = wait_for_response(&mut client, "checkout_commit_response", "commit").await;
    assert_eq!(committed["success"], true, "{committed}");
    assert_eq!(committed["error"], Value::Null);
    assert_eq!(git(&repo, &["log", "-1", "--format=%s"]), "Add notes");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");

    // Publish the branch to origin.
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().expect("utf8")],
    );
    request(
        &mut client,
        json!({"type": "checkout_push_request", "requestId": "push", "cwd": cwd}),
    )
    .await;
    let pushed = wait_for_response(&mut client, "checkout_push_response", "push").await;
    assert_eq!(pushed["success"], true, "{pushed}");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/feature"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    request(
        &mut client,
        json!({"type": "checkout_status_request", "requestId": "status", "cwd": cwd}),
    )
    .await;
    let status = wait_for_response(&mut client, "checkout_status_response", "status").await;
    assert_eq!(status["upstreamState"], "tracked");
    assert_eq!(status["upstreamRef"], "refs/remotes/origin/feature");
    assert_eq!(status["pushRemote"], "origin");
    assert_eq!(status["pullRemote"], "origin");
    assert_eq!(number(&status["aheadOfOrigin"]), 0.0);
    assert_eq!(status["hasRemote"], true);

    // Pull a commit another clone pushed.
    let other = root.path().join("other");
    git(
        root.path(),
        &[
            "clone",
            "-q",
            "-b",
            "feature",
            remote.to_str().expect("utf8"),
            other.to_str().expect("utf8"),
        ],
    );
    configure_repo(&other);
    fs::write(other.join("pulled.txt"), "from elsewhere\n").expect("write");
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "elsewhere"]);
    git(&other, &["push", "-q", "origin", "feature"]);
    request(
        &mut client,
        json!({"type": "checkout_pull_request", "requestId": "pull", "cwd": cwd}),
    )
    .await;
    let pulled = wait_for_response(&mut client, "checkout_pull_response", "pull").await;
    assert_eq!(pulled["success"], true, "{pulled}");
    assert!(repo.join("pulled.txt").exists());

    // Mutations outside a repository report NOT_GIT_REPO.
    let plain = root.path().join("plain");
    fs::create_dir_all(&plain).expect("plain");
    request(
        &mut client,
        json!({"type": "checkout_pull_request", "requestId": "pull-plain", "cwd": plain.to_string_lossy()}),
    )
    .await;
    let not_git = wait_for_response(&mut client, "checkout_pull_response", "pull-plain").await;
    assert_eq!(not_git["success"], false);
    assert_eq!(not_git["error"]["code"], "NOT_GIT_REPO");

    shutdown(handle).await;
}

// ---------------------------------------------------------------------------
// GitHub through a fake gh
// ---------------------------------------------------------------------------

fn github_repo(root: &Path) -> PathBuf {
    let repo = feature_repo(root);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    repo
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_pull_request_and_ci_status_come_from_gh() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let tools = tempfile::tempdir().expect("tools");
    let repo = github_repo(root.path());
    let (gh, log) = fake_gh(tools.path(), true);
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    let cwd = repo.to_string_lossy().into_owned();

    request(
        &mut client,
        json!({"type": "checkout_pr_status_request", "requestId": "pr", "cwd": cwd}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    assert_eq!(pr["githubFeaturesEnabled"], true, "{pr}");
    assert_eq!(pr["authState"], "authenticated");
    assert_eq!(pr["forge"], "github");
    assert_eq!(pr["error"], Value::Null);
    let status = &pr["status"];
    assert_eq!(status["number"], 7);
    assert_eq!(status["state"], "open");
    assert_eq!(status["projectPath"], "acme/widgets");
    assert_eq!(status["reviewDecision"], "pending");
    assert_eq!(status["mergeable"], "MERGEABLE");
    assert_eq!(status["checksStatus"], "pending");
    assert_eq!(status["checks"][0]["name"], "build");
    assert_eq!(status["checks"][0]["status"], "success");
    assert_eq!(status["checks"][0]["duration"], "1m 30s");
    assert_eq!(status["checks"][1]["status"], "pending");

    let calls = fs::read_to_string(&log).expect("gh log");
    assert!(
        calls.contains("api --hostname github.com --silent user"),
        "{calls}"
    );
    assert!(
        calls.contains("pr view --json number,url,title,state,isDraft,baseRefName,headRefName,headRefOid,updatedAt,mergedAt,reviewDecision,mergeable,headRepositoryOwner,statusCheckRollup"),
        "{calls}"
    );

    // The workspace descriptor carries the same pull request and forge.
    create_workspace(&mut client, "create", &repo).await;
    let listing = fetch_workspaces(&mut client, "fetch", false).await;
    let entry = &listing["entries"][0];
    assert_eq!(entry["forge"], "github");
    assert_eq!(entry["forgeWeb"], json!({"host": "github.com"}));
    assert_eq!(
        entry["gitRuntime"]["remoteUrl"],
        "https://github.com/acme/widgets.git"
    );
    assert_eq!(entry["githubRuntime"]["featuresEnabled"], true);
    assert_eq!(entry["githubRuntime"]["pullRequest"]["number"], 7);
    assert_eq!(
        entry["githubRuntime"]["pullRequest"]["checksStatus"],
        "pending"
    );

    shutdown(handle).await;
}

/// A `gh` stand-in for a fork checkout: `gh pr view` in the fork finds
/// nothing, the parent's REST pulls endpoint names pull request 9 and
/// `gh pr view 9 --repo upstream/widgets` reads it.
fn fake_fork_gh(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let script = dir.join("gh");
    let pr = json!({
        "number": 9,
        "url": "https://github.com/upstream/widgets/pull/9",
        "title": "Fork widgets",
        "state": "OPEN",
        "isDraft": false,
        "baseRefName": "main",
        "headRefName": "feature",
        "headRefOid": "0000000000000000000000000000000000000000",
        "updatedAt": "2026-12-01T00:00:00Z",
        "mergedAt": null,
        "reviewDecision": null,
        "mergeable": "MERGEABLE",
        "headRepositoryOwner": {"login": "acme"},
        "statusCheckRollup": []
    });
    let body = format!(
        "#!/bin/sh\necho \"$@\" >> '{log}'\ncase \"$1 $2\" in\n  \"api --hostname\") exit 0 ;;\n  \"api repos/upstream/widgets/pulls?\"*) echo '[{{\"number\":9,\"head\":{{\"sha\":\"x\"}}}}]'; exit 0 ;;\n  \"pr view\") if [ \"$3\" = 9 ]; then cat <<'JSON'\n{pr}\nJSON\n  exit 0; fi; echo 'no pull requests found for branch \"feature\"' >&2; exit 1 ;;\n  \"repo view\") echo '{{\"owner\":{{\"login\":\"acme\"}},\"name\":\"widgets\",\"parent\":{{\"owner\":{{\"login\":\"upstream\"}},\"name\":\"widgets\"}},\"defaultBranchRef\":{{\"name\":\"main\"}}}}'; exit 0 ;;\n  *) echo \"unexpected gh $*\" >&2; exit 1 ;;\nesac\n",
        log = log.display(),
    );
    fs::write(&script, body).expect("write fake gh");
    let mut permissions = fs::metadata(&script).expect("gh metadata").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&script, permissions).expect("chmod fake gh");
    (script, log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_pull_requests_are_looked_up_by_head_owner_in_the_parent() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let tools = tempfile::tempdir().expect("tools");
    let repo = github_repo(root.path());
    let (gh, log) = fake_fork_gh(tools.path());
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    let cwd = repo.to_string_lossy().into_owned();

    request(
        &mut client,
        json!({"type": "checkout_pr_status_request", "requestId": "pr", "cwd": cwd}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    assert_eq!(pr["error"], Value::Null, "{pr}");
    assert_eq!(pr["status"]["number"], 9, "{pr}");
    assert_eq!(pr["status"]["projectPath"], "upstream/widgets");

    let calls = fs::read_to_string(&log).expect("gh log");
    assert!(
        calls.contains("repo view acme/widgets --json owner,name,parent,defaultBranchRef"),
        "{calls}"
    );
    assert!(
        calls.contains(
            "api repos/upstream/widgets/pulls?state=all&per_page=100&head=acme%3Afeature"
        ),
        "{calls}"
    );
    assert!(
        calls.contains("pr view 9 --repo upstream/widgets"),
        "{calls}"
    );
    assert!(!calls.contains("pr list"), "{calls}");

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_tracking_the_base_branch_is_looked_up_by_its_own_name() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let tools = tempfile::tempdir().expect("tools");
    let repo = github_repo(root.path());
    // `git checkout -b feature origin/main` tracks the base branch.
    git(&repo, &["config", "branch.feature.remote", "origin"]);
    git(
        &repo,
        &["config", "branch.feature.merge", "refs/heads/main"],
    );
    let (gh, log) = fake_fork_gh(tools.path());
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    let cwd = repo.to_string_lossy().into_owned();

    request(
        &mut client,
        json!({"type": "checkout_pr_status_request", "requestId": "pr", "cwd": cwd}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    assert_eq!(pr["status"]["number"], 9, "{pr}");
    let calls = fs::read_to_string(&log).expect("gh log");
    assert!(
        calls.contains("head=acme%3Afeature") && !calls.contains("head=acme%3Amain"),
        "{calls}"
    );

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_auth_failures_and_missing_gh_degrade_to_disabled_features() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let tools = tempfile::tempdir().expect("tools");
    let repo = github_repo(root.path());
    let (gh, _log) = fake_gh(tools.path(), false);
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    let cwd = repo.to_string_lossy().into_owned();
    request(
        &mut client,
        json!({"type": "checkout_pr_status_request", "requestId": "pr", "cwd": cwd}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    assert_eq!(pr["githubFeaturesEnabled"], false);
    assert_eq!(pr["authState"], "unauthenticated");
    assert_eq!(pr["status"], Value::Null);
    assert_eq!(pr["error"], Value::Null);
    shutdown(handle).await;

    let home = tempfile::tempdir().expect("home");
    let handle = start(
        &home,
        integrations(tools.path().join("absent-gh"), no_claude()),
    )
    .await;
    let mut client = connect(&handle).await;
    request(
        &mut client,
        json!({"type": "checkout_pr_status_request", "requestId": "pr", "cwd": cwd}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    assert_eq!(pr["githubFeaturesEnabled"], false);
    assert_eq!(pr["authState"], "cli_missing");
    assert_eq!(pr["status"], Value::Null);
    shutdown(handle).await;
}

// ---------------------------------------------------------------------------
// Pin and project list
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pin_set_persists_pinned_at_and_pushes_an_upsert() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    let created = create_workspace(&mut client, "create", root.path()).await;
    let workspace_id = created["id"].as_str().expect("id").to_owned();
    fetch_workspaces(&mut client, "fetch", true).await;

    request(
        &mut client,
        json!({"type": "workspace.pin.set.request", "requestId": "pin",
               "workspaceId": workspace_id, "pinned": true}),
    )
    .await;
    let response = wait_for_response(&mut client, "workspace.pin.set.response", "pin").await;
    assert_eq!(response["accepted"], true);
    assert_eq!(response["error"], Value::Null);
    let pinned_at = response["pinnedAt"].as_str().expect("pinnedAt").to_owned();
    let update = wait_for(&mut client, |message| message["type"] == "workspace_update").await;
    assert_eq!(update["payload"]["workspace"]["id"], workspace_id.as_str());
    assert_eq!(
        update["payload"]["workspace"]["pinnedAt"],
        pinned_at.as_str()
    );
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("projects").join("workspaces.v2.json"))
            .expect("workspaces.v2.json"),
    )
    .expect("json");
    assert!(
        stored
            .to_string()
            .contains(&format!("\"pinnedAt\":\"{pinned_at}\"")),
        "{stored}"
    );

    request(
        &mut client,
        json!({"type": "workspace.pin.set.request", "requestId": "unpin",
               "workspaceId": workspace_id, "pinned": false}),
    )
    .await;
    let response = wait_for_response(&mut client, "workspace.pin.set.response", "unpin").await;
    assert_eq!(response["accepted"], true);
    assert_eq!(response["pinnedAt"], Value::Null);
    let update = wait_for(&mut client, |message| message["type"] == "workspace_update").await;
    assert_eq!(update["payload"]["workspace"]["pinnedAt"], Value::Null);

    request(
        &mut client,
        json!({"type": "workspace.pin.set.request", "requestId": "missing",
               "workspaceId": "wks_0000000000000000", "pinned": true}),
    )
    .await;
    let response = wait_for_response(&mut client, "workspace.pin.set.response", "missing").await;
    assert_eq!(response["accepted"], false);
    assert_eq!(response["pinnedAt"], Value::Null);
    assert_eq!(response["error"], "Workspace not found");

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_list_returns_active_projects() {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::create_dir_all(&first).expect("first");
    fs::create_dir_all(&second).expect("second");
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let (mut client, info) = connect_with_info(&handle).await;
    for feature in ["projectList", "workspacePinning"] {
        assert_eq!(
            info["payload"]["features"][feature], true,
            "server_info advertises {feature}: {info}"
        );
    }
    request(
        &mut client,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "events",
            "events": ["project.update"],
        }),
    )
    .await;
    wait_for_response(
        &mut client,
        "session.events.set_subscription.response",
        "events",
    )
    .await;
    request(
        &mut client,
        json!({
            "type": "workspace.create.request",
            "requestId": "first",
            "source": {"kind": "directory", "path": first.to_string_lossy()},
        }),
    )
    .await;
    // A creation that registers a project announces it before replying.
    let update = wait_for(&mut client, |message| {
        message["type"] == "project.update" && message["payload"]["kind"] == "upsert"
    })
    .await;
    assert_eq!(
        update["payload"]["project"]["projectDisplayName"], "first",
        "{update}"
    );
    wait_for_response(&mut client, "workspace.create.response", "first").await;
    create_workspace(&mut client, "second", &second).await;
    request(
        &mut client,
        json!({"type": "project.list.request", "requestId": "projects"}),
    )
    .await;
    let response = wait_for_response(&mut client, "project.list.response", "projects").await;
    let names: Vec<&str> = response["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .filter_map(|project| project["projectDisplayName"].as_str())
        .collect();
    assert_eq!(names.len(), 2, "{response}");
    assert!(
        names.contains(&"first") && names.contains(&"second"),
        "{names:?}"
    );
    shutdown(handle).await;
}

// ---------------------------------------------------------------------------
// Usage reports
// ---------------------------------------------------------------------------

async fn list_usage(
    client: &mut ClientWebSocket,
    request_id: &str,
    force: bool,
) -> (Vec<Value>, Value) {
    request(
        client,
        json!({"type": "usage.list_reports.request", "requestId": request_id, "forceRefresh": force}),
    )
    .await;
    let mut updates = Vec::new();
    loop {
        let message = next_message(client).await;
        if message["payload"]["requestId"] != request_id {
            continue;
        }
        match message["type"].as_str() {
            Some("usage.list_reports.update") => updates.push(message["payload"]["report"].clone()),
            Some("usage.list_reports.response") => return (updates, message["payload"].clone()),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_profile_resolves_missing_ids_and_survives_forced_refresh() {
    let home = tempfile::tempdir().expect("home");
    let login = ClaudeCredentials {
        account_uuid: None,
        organization_uuid: None,
        ..credentials(None)
    };
    let claude = FakeClaude::new(
        Some(login),
        vec![
            http(200, json!({"five_hour":{"utilization":10}})),
            http(200, json!({"five_hour":{"utilization":20}})),
            http(429, json!({})),
        ],
    );
    claude.profiles.lock().expect("profiles").push(http(
        200,
        json!({
            "account": {"uuid": "remote", "email": "user@example.org"},
            "organization": {
                "uuid": "team",
                "organization_type": " claude_max ",
                "rate_limit_tier": "default_claude_max_5x"
            }
        }),
    ));
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;
    for (id, force) in [
        ("initial", false),
        ("cached", false),
        ("refresh", true),
        ("deferred", true),
    ] {
        let (reports, _) = list_usage(&mut client, id, force).await;
        let report = &reports[0];
        assert_eq!(report["id"], "claude:remote.team");
        assert_eq!(report["account"]["label"], "user@example.org");
        assert_eq!(report["report"]["planLabel"], "Max 5x");
        assert_eq!(report["refreshDeferred"].is_object(), id == "deferred");
    }
    assert_eq!(claude.profile_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 3);
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_profile_failure_keeps_locator_and_profile_429_blocks_both_endpoints() {
    let home = tempfile::tempdir().expect("home");
    let login = ClaudeCredentials {
        account_uuid: None,
        organization_uuid: None,
        ..credentials(None)
    };
    let claude = FakeClaude::new(
        Some(login),
        vec![http(200, json!({"five_hour":{"utilization":15}}))],
    );
    claude
        .profiles
        .lock()
        .expect("profiles")
        .extend([Err("offline".into()), http(429, json!({}))]);
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;
    let (reports, _) = list_usage(&mut client, "offline", true).await;
    assert_eq!(
        reports[0]["id"],
        "claude:6b8bec29e85029d6d60326b04f0b97b8a5d461069ff3633e0da53dc46e7831fa"
    );
    assert_eq!(reports[0]["account"], json!({}));
    assert_eq!(reports[0]["report"]["planLabel"], "Max 20x");
    for id in ["limited", "waiting"] {
        let (reports, _) = list_usage(&mut client, id, true).await;
        assert!(reports[0]["refreshDeferred"].is_object(), "{reports:?}");
    }
    assert_eq!(claude.profile_fetches.load(Ordering::SeqCst), 2);
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 1);
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_reports_map_claude_windows_and_cache_for_fifteen_minutes() {
    let home = tempfile::tempdir().expect("home");
    let claude = FakeClaude::new(
        Some(credentials(Some(4_102_444_800_000))),
        vec![
            http(
                200,
                json!({
                    "five_hour": {"utilization": 42, "resets_at": "2026-12-12T10:00:00Z"},
                    "seven_day": {"utilization": 91, "resets_at": "2026-12-15T00:00:00Z"},
                    "extra_usage": {"is_enabled": false}
                }),
            ),
            http(200, json!({"five_hour": {"utilization": 50}})),
        ],
    );
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;

    let (reports, response) = list_usage(&mut client, "usage", false).await;
    assert_eq!(response["error"], Value::Null);
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report["id"], "claude:acct.org");
    assert_eq!(report["sourceId"], "claude");
    assert_eq!(report["sourceLabel"], "Claude");
    // Upstream inlines the Claude usage source's icon.svg into every entry.
    assert!(
        report["icon"]
            .as_str()
            .is_some_and(|svg| svg.starts_with("<svg") && svg.contains("fill=\"currentColor\"")),
        "{report}"
    );
    assert!(report["successfulAt"].is_string());
    let body = &report["report"];
    assert_eq!(body["status"], "available");
    assert_eq!(body["planLabel"], "Max 20x");
    assert_eq!(body["windows"][0]["id"], "five_hour");
    assert_eq!(body["windows"][0]["shortLabel"], "5h");
    assert_eq!(body["windows"][0]["usedPct"], 42.0);
    assert_eq!(body["windows"][0]["remainingPct"], 58.0);
    assert_eq!(body["windows"][0]["tone"], "ok");
    assert_eq!(body["windows"][0]["durationSeconds"], 18000.0);
    assert_eq!(body["windows"][1]["id"], "weekly");
    assert_eq!(body["windows"][1]["tone"], "danger");
    assert_eq!(body["details"][0]["value"], "Disabled");

    // Cached for 15 minutes unless forced.
    let (cached, _) = list_usage(&mut client, "usage-2", false).await;
    assert_eq!(cached[0]["report"]["windows"][0]["usedPct"], 42.0);
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 1);
    // Older clients read the same report as a list of providers.
    request(
        &mut client,
        json!({"type": "provider.usage.list.request", "requestId": "legacy"}),
    )
    .await;
    let legacy = wait_for_response(&mut client, "provider.usage.list.response", "legacy").await;
    assert_eq!(legacy["fetchedAt"], cached[0]["fetchedAt"]);
    let [provider] = legacy["providers"].as_array().unwrap().as_slice() else {
        panic!("one provider in {legacy}");
    };
    assert_eq!(provider["providerId"], cached[0]["sourceId"]);
    assert_eq!(provider["status"], "available");
    assert_eq!(provider["windows"], cached[0]["report"]["windows"]);
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 1);
    let (forced, _) = list_usage(&mut client, "usage-3", true).await;
    assert_eq!(forced[0]["report"]["windows"][0]["usedPct"], 50.0);
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 2);

    // A report id that is not this login selects nothing.
    request(
        &mut client,
        json!({"type": "usage.list_reports.request", "requestId": "other", "reportIds": ["claude:someone"]}),
    )
    .await;
    let response = wait_for(&mut client, |message| {
        message["payload"]["requestId"] == "other"
    })
    .await;
    assert_eq!(response["type"], "usage.list_reports.response");

    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_reports_surface_expired_rejected_and_rate_limited_logins() {
    // Expired login: no API call.
    let home = tempfile::tempdir().expect("home");
    let claude = FakeClaude::new(Some(credentials(Some(1_000))), Vec::new());
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;
    let (reports, _) = list_usage(&mut client, "expired", false).await;
    let report = &reports[0];
    assert_eq!(report["report"]["status"], "unavailable");
    assert_eq!(report["report"]["problem"]["kind"], "expired");
    assert_eq!(
        report["report"]["problem"]["expiresAt"],
        "1970-01-01T00:00:01.000Z"
    );
    assert_eq!(report["report"]["problem"]["refreshedBy"], "claude");
    assert_eq!(report["loginErrors"][0]["harness"], "Claude");
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 0);
    shutdown(handle).await;

    // Rejected token, then a 429 with its wait.
    let home = tempfile::tempdir().expect("home");
    let claude = FakeClaude::new(
        Some(credentials(None)),
        vec![
            http(401, json!({})),
            Ok(ClaudeHttpResponse {
                status: 429,
                retry_after: Some("0".to_owned()),
                body: String::new(),
            }),
        ],
    );
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;
    claude.profiles.lock().expect("profiles").push(http(
        200,
        json!({
            "account":{"uuid":"acct","email":"user@example.org"},
            "organization":{"uuid":"org"}
        }),
    ));
    let (reports, _) = list_usage(&mut client, "rejected", true).await;
    assert_eq!(reports[0]["account"]["label"], "user@example.org");
    assert_eq!(reports[0]["report"]["problem"]["kind"], "rejected");
    assert_eq!(reports[0]["report"]["problem"]["status"], 401);
    let (reports, response) = list_usage(&mut client, "limited", true).await;
    assert_eq!(response["error"], Value::Null);
    assert_eq!(reports[0]["report"]["status"], "error");
    assert_eq!(reports[0]["report"]["error"], "Rate limited by Claude.");
    assert!(reports[0]["report"]["retryAt"].is_string());
    // While the login waits, a forced refresh does not call the API.
    let (reports, _) = list_usage(&mut client, "waiting", true).await;
    assert_eq!(reports[0]["report"]["error"], "Rate limited by Claude.");
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 2);
    shutdown(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_reports_answer_without_logins_and_honour_usage_off() {
    let home = tempfile::tempdir().expect("home");
    let handle = start(&home, integrations(home.path().join("no-gh"), no_claude())).await;
    let mut client = connect(&handle).await;
    let (reports, response) = list_usage(&mut client, "none", false).await;
    assert!(reports.is_empty());
    assert_eq!(response["error"], Value::Null);
    // An agent-scoped request names a live agent (upstream `listAgentReports`).
    request(
        &mut client,
        json!({"type": "usage.list_reports.request", "requestId": "agent", "agentId": "nope"}),
    )
    .await;
    let response = wait_for_response(&mut client, "usage.list_reports.response", "agent").await;
    assert_eq!(response["error"], "Unknown agent: nope");
    shutdown(handle).await;

    let home = tempfile::tempdir().expect("home");
    fs::write(
        home.path().join("config.json"),
        json!({"daemon": {"usage": {"enabled": false}}}).to_string(),
    )
    .expect("config");
    let claude = FakeClaude::new(Some(credentials(None)), Vec::new());
    let handle = start(
        &home,
        integrations(home.path().join("no-gh"), claude.clone()),
    )
    .await;
    let mut client = connect(&handle).await;
    let (reports, response) = list_usage(&mut client, "off", false).await;
    assert!(reports.is_empty());
    assert_eq!(response["error"], "Usage is off on this host.");
    request(
        &mut client,
        json!({"type": "provider.usage.list.request", "requestId": "legacy-off"}),
    )
    .await;
    let refused = wait_for_response(&mut client, "rpc_error", "legacy-off").await;
    assert_eq!(refused["error"], "Usage is off on this host.");
    assert_eq!(refused["code"], "provider_usage_list_failed");
    assert_eq!(claude.fetches.load(Ordering::SeqCst), 0);
    shutdown(handle).await;
}

#[tokio::test]
async fn forge_search_lists_both_kinds_and_normalizes_legacy_queries() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let repo = github_repo(root.path());
    let (gh, log) = fake_gh(tools.path(), true);
    fs::write(&gh, r#"#!/bin/sh
echo "$@" >> "$0.log"
case "$1 $2" in
  "api --hostname") exit 0 ;;
  "issue list") echo '[{"number":1,"title":"Bug","state":"OPEN","url":"u","labels":[{"name":"bug"},{"name":""}],"body":null,"updatedAt":"2026-01-01T00:00:00Z"}]' ;;
  "pr list") echo '[{"number":2,"title":"Fix","state":"OPEN","url":"v","labels":[],"body":"fixed","baseRefName":"main","headRefName":"topic","updatedAt":"2026-01-02T00:00:00Z"}]' ;;
  *) exit 1 ;;
esac
"#).unwrap();
    let handle = start(&home, integrations(gh, no_claude())).await;
    let (mut client, info) = connect_with_info(&handle).await;
    assert_eq!(info["payload"]["features"]["forgeSearch"], true);
    let (mut restricted, _) = connect_as(&handle, Some(json!(["daemon.read"]))).await;
    for kind in ["forge.search.request", "github_search_request"] {
        request(
            &mut restricted,
            json!({"type":kind,"cwd":repo,"query":"","requestId":kind}),
        )
        .await;
        let denied = wait_for_response(&mut restricted, "rpc_error", kind).await;
        assert_eq!(denied["code"], "access_denied");
        assert_eq!(denied["requestType"], kind);
    }
    request(
        &mut client,
        json!({"type":"forge.search.request","cwd":repo,"query":"","requestId":"both"}),
    )
    .await;
    let result = wait_for_response(&mut client, "forge.search.response", "both").await;
    assert_eq!(result["authState"], "authenticated");
    assert!(result["error"].is_null());
    let items = result["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["kind"], "change_request");
    assert_eq!(items[0]["headRefName"], "topic");
    assert_eq!(items[1]["kind"], "issue");
    assert_eq!(items[1]["forge"], "github");
    assert_eq!(items[1]["labels"], json!(["bug"]));
    assert_eq!(items[1].get("baseRefName"), Some(&Value::Null));
    request(&mut client,json!({"type":"github_search_request","cwd":repo,"query":" https://github.com/a/b/pull/2#x ","kinds":["pr","github-pr"],"limit":1,"requestId":"legacy"})).await;
    let result = wait_for_response(&mut client, "github_search_response", "legacy").await;
    assert_eq!(result["items"][0]["kind"], "pr");
    assert_eq!(result["githubFeaturesEnabled"], true);
    assert_eq!(result["featuresEnabled"], true);
    let calls = fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches(" list ").count(), 3);
    assert!(calls.contains(
        "issue list --search  --json number,title,url,state,body,labels,updatedAt --limit 20"
    ));
    assert!(calls.contains("pr list --search 2 --json number,title,url,state,body,labels,baseRefName,headRefName,updatedAt --limit 1"));
    shutdown(handle).await;
}

#[tokio::test]
async fn forge_search_uses_checkout_list_auth_and_keeps_partial_results() {
    let home = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let (gh, log) = fake_gh(tools.path(), false);
    fs::write(
        &gh,
        r#"#!/bin/sh
echo "$@" >> "$0.log"
case "$1 $4" in
  "issue partial") echo '[{"number":42}]'; exit 0 ;;
  "issue network") echo "network unavailable" >&2; exit 1 ;;
esac
echo "Authentication required" >&2
exit 1
"#,
    )
    .unwrap();
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    for (query, count) in [("partial", 1), ("network", 0)] {
        request(&mut client,json!({"type":"github_search_request","cwd":tools.path(),"query":query,"requestId":query})).await;
        let result = wait_for_response(&mut client, "github_search_response", query).await;
        assert_eq!(result["authState"], "authenticated");
        assert_eq!(result["items"].as_array().unwrap().len(), count);
    }
    assert!(!fs::read_to_string(log).unwrap().contains("api --hostname"));
    shutdown(handle).await;
}

#[tokio::test]
async fn forge_search_starts_both_lists_concurrently() {
    let home = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let (gh, _) = fake_gh(tools.path(), true);
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$1" in
  issue) other=pr ;;
  pr) other=issue ;;
  *) exit 0 ;;
esac
touch "$0.$1"
i=0
while [ ! -f "$0.$other" ]; do
  i=$((i+1))
  [ "$i" -lt 100 ] || exit 1
  sleep 0.02
done
echo '[{"number":1}]'
"#,
    )
    .unwrap();
    let handle = start(&home, integrations(gh, no_claude())).await;
    let mut client = connect(&handle).await;
    request(&mut client,json!({"type":"github_search_request","cwd":tools.path(),"query":"","requestId":"parallel"})).await;
    let result = wait_for_response(&mut client, "github_search_response", "parallel").await;
    assert_eq!(result["items"].as_array().unwrap().len(), 2);
    shutdown(handle).await;
}

#[tokio::test]
async fn forge_search_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let repo = github_repo(root.path());
    let tools = tempfile::tempdir().unwrap();
    for (gh, state) in [
        (tools.path().join("missing-gh"), "cli_missing"),
        (fake_gh(tools.path(), false).0, "unauthenticated"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let handle = start(&home, integrations(gh, no_claude())).await;
        let mut client = connect(&handle).await;
        for (cwd, expected) in [(repo.as_path(), state), (root.path(), "no_remote")] {
            request(&mut client,json!({"type":"forge.search.request","cwd":cwd,"query":"test","requestId":expected})).await;
            let result = wait_for_response(&mut client, "forge.search.response", expected).await;
            assert_eq!(
                result,
                json!({"items":[],"error":null,"authState":expected,"requestId":expected})
            );
        }
        shutdown(handle).await;
    }
}

mod merge_archive {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        Clean,
        Disabled,
        AlreadyMerged,
        Dirty,
        WrongHead,
    }

    async fn check(case: Case) {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let repo = feature_repo(root.path());
        let bare = root.path().join("origin.git");
        git(&repo, &["init", "--bare", bare.to_str().unwrap()]);
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-u", "origin", "feature", "main"]);
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        );
        git(&repo, &["checkout", "main"]);
        let path = home.path().join("worktrees/abcdefgh/feature");
        git(
            &repo,
            &["worktree", "add", path.to_str().unwrap(), "feature"],
        );
        let cwd = fs::canonicalize(path).unwrap();
        let head = git(&cwd, &["rev-parse", "HEAD"]);
        if case == Case::Dirty {
            fs::write(cwd.join("untracked"), "keep").unwrap();
        }
        let (gh, log) = fake_gh(root.path(), true);
        let data = root.path().join("pr.json");
        let mut pr: Value = serde_json::from_slice(&fs::read(&data).unwrap()).unwrap();
        if case != Case::WrongHead {
            pr["headRefOid"] = json!(head);
        }
        let mut merged = pr.clone();
        merged["state"] = json!("MERGED");
        merged["mergedAt"] = json!("2026-12-02T00:00:00Z");
        let initial_pr = if case == Case::AlreadyMerged {
            &merged
        } else {
            &pr
        };
        fs::write(&data, initial_pr.to_string()).unwrap();
        let handle = start(&home, integrations(gh, no_claude())).await;
        let mut client = connect(&handle).await;
        if case != Case::Disabled {
            request(
                &mut client,
                json!({"type":"set_daemon_config_request","requestId":"enable",
                "config":{"autoArchiveAfterMerge":true}}),
            )
            .await;
            let reply =
                wait_for_response(&mut client, "set_daemon_config_response", "enable").await;
            assert_eq!(reply["config"]["autoArchiveAfterMerge"], true, "{reply}");
        }
        create_workspace(&mut client, "create", &cwd).await;
        request(
            &mut client,
            json!({"type":"checkout_pr_status_request","requestId":"initial","cwd":cwd}),
        )
        .await;
        let initial =
            wait_for_response(&mut client, "checkout_pr_status_response", "initial").await;
        assert_eq!(
            initial["status"]["isMerged"],
            case == Case::AlreadyMerged,
            "{initial}"
        );
        let polls = || fs::read_to_string(&log).unwrap().matches("pr view").count();
        let before = polls();
        fs::write(&data, merged.to_string()).unwrap();
        request(
            &mut client,
            json!({"type":"checkout.refresh.request","requestId":"merge","cwd":cwd}),
        )
        .await;
        let reply = wait_for_response(&mut client, "checkout.refresh.response", "merge").await;
        assert_eq!(reply["success"], true, "{reply}");
        let record = || {
            let data = fs::read(home.path().join("projects/workspaces.v2.json")).unwrap();
            serde_json::from_slice::<Value>(&data).unwrap()[0].clone()
        };
        if matches!(case, Case::Clean | Case::Dirty | Case::WrongHead) {
            bounded(async {
                while polls() < before + 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        }
        if case == Case::Clean {
            bounded(async {
                while record()["archivedAt"].is_null() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert_eq!(
                record()["autoArchivedChangeRequestUrl"],
                initial["status"]["url"]
            );
        } else {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(record()["archivedAt"].is_null());
            assert!(record()["autoArchivedChangeRequestUrl"].is_null());
            assert!(cwd.is_dir());
            if matches!(case, Case::Disabled | Case::AlreadyMerged) {
                assert_eq!(polls(), before + 1);
            }
        }
        shutdown(handle).await;
    }

    #[tokio::test]
    async fn clean_pushed_worktree() {
        check(Case::Clean).await;
    }
    #[tokio::test]
    async fn disabled() {
        check(Case::Disabled).await;
    }
    #[tokio::test]
    async fn initially_merged() {
        check(Case::AlreadyMerged).await;
    }
    #[tokio::test]
    async fn dirty() {
        check(Case::Dirty).await;
    }
    #[tokio::test]
    async fn wrong_head() {
        check(Case::WrongHead).await;
    }
}
