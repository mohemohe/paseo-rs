//! Offline forge resolution through real daemon sessions and scripted CLIs.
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
async fn shutdown(handle: DaemonHandle) {
    bounded(handle.shutdown()).await.expect("daemon shutdown");
}
struct Offline;
impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude request")
    }
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"{name} $GH_HOST $*\" >> '{}'\n{body}\n",
            dir.join("calls").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn integrations(dir: &Path) -> DaemonIntegrations {
    let pr = |number, login: &str| json!({"number":number,"url":format!("https://github.com/acme/widgets/pull/{number}"),"title":"Widgets","state":"OPEN","headRefName":"feature","baseRefName":"main","headRepositoryOwner":{"login":login}});
    let gh_program = script(
        dir,
        "gh",
        &format!(
            r#"
case "$1 $2" in
 "api --hostname") case "$3" in github.com|ghe.example.com|ambiguous.test) exit 0;; *) exit 1;; esac;;
 "repo view") echo '{{"parent":{{"owner":{{"login":"upstream"}},"name":"widgets"}}}}';;
 "pr view") if [ "$3" = 42 ]; then echo '{}'; else echo '{}'; fi;;
 "pr list") echo '[{},{}]';;
 *) exit 1;;
esac"#,
            pr(42, "acme"),
            pr(7, "acme"),
            pr(8, "other"),
            pr(9, "FORK")
        ),
    );
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program,
        ssh_program: script(
            dir,
            "ssh",
            r#"[ "$*" = "-G work" ] || exit 1
echo "HostName GitHub.COM.""#,
        ),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: script(
            dir,
            "glab",
            r#"case "$*" in
"auth status --hostname gitlab.com"|"auth status --hostname lab.test"|"auth status --hostname ambiguous.test") exit 0;;
*) exit 1;;
esac"#,
        ),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        claude_usage: Arc::new(Offline),
        git_poll_interval: Duration::from_secs(60),
    }
}

async fn checkout(url: &str, setup: impl FnOnce(&Path)) -> (Value, Value, String) {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let repo = feature_repo(root.path());
    git(&repo, &["remote", "add", "origin", url]);
    setup(&repo);
    let handle = start(&home, integrations(root.path())).await;
    let mut client = connect(&handle).await;
    request(
        &mut client,
        json!({"type":"checkout_pr_status_request","requestId":"pr","cwd":repo}),
    )
    .await;
    let pr = wait_for_response(&mut client, "checkout_pr_status_response", "pr").await;
    create_workspace(&mut client, "create", &repo).await;
    let listing = fetch_workspaces(&mut client, "fetch", false).await;
    shutdown(handle).await;
    (
        pr,
        listing["entries"][0].clone(),
        fs::read_to_string(root.path().join("calls")).unwrap(),
    )
}

#[tokio::test]
async fn enterprise_and_parent() {
    let (pr, entry, calls) = checkout("https://ghe.example.com/acme/widgets.git", |_| {}).await;
    assert_eq!(pr["forge"], "github", "{pr} {calls}");
    assert_eq!(
        entry["forgeWeb"],
        json!({"host":"ghe.example.com","referenceRepository":"upstream/widgets"})
    );
    assert!(calls.contains("gh ghe.example.com pr view"), "{calls}");
    assert!(calls.contains("gh ghe.example.com repo view acme/widgets --json parent"));
    assert_eq!(
        calls
            .matches("api --hostname ghe.example.com --silent user")
            .count(),
        1
    );
}
#[tokio::test]
async fn ssh_alias() {
    let (_, entry, calls) = checkout("git@work:acme/widgets.git", |_| {}).await;
    assert_eq!(entry["forge"], "github", "{entry} {calls}");
    assert_eq!(entry["forgeWeb"]["host"], "github.com");
    assert_eq!(calls.matches("-G work").count(), 1);
}
#[tokio::test]
async fn gitlab_cloud_and_self_managed() {
    for host in ["gitlab.com", "lab.test"] {
        let (_, entry, calls) = checkout(&format!("https://{host}/acme/widgets.git"), |_| {}).await;
        assert_eq!(entry["forge"], "gitlab", "{entry} {calls}");
        assert_eq!(entry["forgeWeb"]["host"], host);
        assert_eq!(entry["githubRuntime"]["featuresEnabled"], true);
        assert!(entry["githubRuntime"]["pullRequest"].is_null());
    }
}
#[tokio::test]
async fn unknown_and_ambiguous() {
    for host in ["work", "ambiguous.test"] {
        let (pr, entry, calls) =
            checkout(&format!("https://{host}/acme/widgets.git"), |_| {}).await;
        assert_eq!(pr["forge"], host, "{pr} {calls}");
        assert_eq!(pr["authState"], "unauthenticated");
        assert!(entry["forgeWeb"].is_null());
        assert!(!calls.contains("-G work"));
        assert!(calls.contains("api --hostname") && calls.contains("auth status --hostname"));
    }
}
#[tokio::test]
async fn tracked_fork_owner() {
    let (pr, _, calls) = checkout("https://github.com/acme/widgets.git", |repo| {
        git(
            repo,
            &["remote", "add", "fork", "git@github.com:fork/widgets.git"],
        );
        git(repo, &["config", "branch.feature.remote", "fork"]);
        git(
            repo,
            &["config", "branch.feature.merge", "refs/heads/feature"],
        );
    })
    .await;
    assert_eq!(pr["status"]["number"], 9, "{pr} {calls}");
    assert!(calls.contains("--head feature"));
}
#[tokio::test]
async fn worktree_number() {
    let (pr,_,calls)=checkout("https://github.com/acme/widgets.git",|repo|{
        let dir=repo.join(".git/paseo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("worktree.json"),json!({"changeRequestLookupTarget":{"localBranchName":"feature","headRef":"feature","changeRequestNumber":42}}).to_string()).unwrap();
    }).await;
    assert_eq!(pr["status"]["number"], 42, "{pr} {calls}");
    assert!(calls.contains("pr view 42"));
}
