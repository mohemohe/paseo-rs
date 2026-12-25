//! Checkout RPCs over the websocket transport, using local repositories only.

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
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

struct Offline;

impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude usage request")
    }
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

async fn connect_as(handle: &DaemonHandle, permissions: Option<Value>) -> (ClientWebSocket, Value) {
    let url = format!("ws://{}/ws", handle.local_addr());
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake");
    let mut hello = json!({
        "type": "hello",
        "clientId": "checkout-actions-test",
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

struct Fixture {
    root: TempDir,
    repo: PathBuf,
    daemon: DaemonHandle,
    client: ClientWebSocket,
    events: Vec<Value>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        configure_repo(&repo);
        fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(repo.join("remove"), "gone\n").unwrap();
        fs::write(repo.join("old name"), "renamed\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "initial"]);
        git(&repo, &["checkout", "-qb", "feature"]);
        fs::write(repo.join("feature.txt"), "added\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "feature"]);

        let gh_program = root.path().join("gh");
        fs::write(&gh_program, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(
            &gh_program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let daemon = start(
            &root,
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
                git_poll_interval: Duration::from_secs(60),
                commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
                claude_usage: Arc::new(Offline),
            },
        )
        .await;
        let (client, info) = connect_as(&daemon, None).await;
        for name in ["checkoutRefresh", "checkoutCommitPaths"] {
            assert_eq!(info["payload"]["features"][name], true, "{info}");
        }
        Self {
            root,
            repo,
            client,
            daemon,
            events: Vec::new(),
        }
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.repo, args)
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.repo.join(file), text).unwrap();
    }

    async fn rpc(&mut self, mut message: Value, expected: &str) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        message["requestId"] = json!(id);
        self.events.clear();
        request(&mut self.client, message).await;
        bounded(async {
            loop {
                let reply = next_message(&mut self.client).await;
                if reply["payload"]["requestId"] == id {
                    assert_eq!(reply["type"], expected, "{reply}");
                    return reply["payload"].clone();
                }
                self.events.push(reply);
            }
        })
        .await
    }

    async fn action(&mut self, kind: &str, mut args: Value) -> Value {
        args["type"] = json!(kind);
        args["cwd"] = json!(self.repo);
        let payload = self.rpc(args, &kind.replace("request", "response")).await;
        assert_eq!(payload["cwd"], json!(self.repo));
        payload
    }

    async fn success(&mut self, kind: &str, args: Value) -> Value {
        let payload = self.action(kind, args).await;
        assert_eq!(payload["success"], true, "{payload}");
        assert_eq!(payload.get("error"), Some(&Value::Null));
        payload
    }

    async fn finish(self) {
        bounded(self.daemon.shutdown()).await.unwrap();
    }
}

#[tokio::test]
async fn refresh_and_switch_publish_observed_workspace() {
    let mut f = Fixture::new().await;
    let created = f
        .rpc(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":f.repo}}),
            "workspace.create.response",
        )
        .await;
    assert_eq!(created["workspace"]["branch"], "feature", "{created}");
    f.rpc(
        json!({"type":"fetch_workspaces_request", "subscribe":{}}),
        "fetch_workspaces_response",
    )
    .await;
    f.success("checkout.refresh.request", json!({})).await;
    let switched = f
        .success("checkout_switch_branch_request", json!({"branch":"main"}))
        .await;
    assert_eq!(switched["branch"], "main");
    assert_eq!(switched["source"], "local");
    assert_eq!(f.git(&["branch", "--show-current"]), "main");
    assert!(
        f.events
            .iter()
            .any(|event| event["type"] == "workspace_update"
                && event["payload"]["workspace"]["branch"] == "main"),
        "before switch response: {:?}",
        f.events
    );
    f.finish().await;
}

#[tokio::test]
async fn qualified_switch_resolves_local_branch_and_echoes_request() {
    let mut f = Fixture::new().await;
    f.git(&["branch", "topic"]);
    for (requested, expected) in [
        ("refs/heads/topic", "topic"),
        ("origin/main", "main"),
        ("refs/remotes/origin/topic", "topic"),
    ] {
        let switched = f
            .success(
                "checkout_switch_branch_request",
                json!({"branch":requested}),
            )
            .await;
        assert_eq!(switched["branch"], requested);
        assert_eq!(switched["source"], "local");
        assert_eq!(f.git(&["branch", "--show-current"]), expected);
    }
    f.finish().await;
}

#[tokio::test]
async fn remote_switch_tracks_origin_and_failed_switches_omit_source() {
    let mut f = Fixture::new().await;
    let bare = f.root.path().join("origin.git");
    f.git(&["init", "--bare", bare.to_str().unwrap()]);
    f.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    f.git(&["push", "origin", "main:refs/heads/remote-only"]);
    let switched = f
        .success(
            "checkout_switch_branch_request",
            json!({"branch":"remote-only"}),
        )
        .await;
    assert_eq!(switched["source"], "remote");
    assert_eq!(
        f.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/remote-only"
    );
    for (branch, message) in [
        ("missing", "Branch not found: missing"),
        ("origin/-bad", "Invalid branch: -bad"),
        ("bad..name", "Invalid branch: bad..name"),
        (
            "main",
            "Working directory has uncommitted changes. Commit or stash before switching branches.",
        ),
    ] {
        if branch == "main" {
            f.write("dirty", "text");
        }
        let failed = f
            .action("checkout_switch_branch_request", json!({"branch":branch}))
            .await;
        assert_eq!(failed["success"], false);
        assert_eq!(failed["branch"], branch);
        assert!(failed.get("source").is_none());
        assert_eq!(failed["error"], json!({"code":"UNKNOWN","message":message}));
        assert_eq!(f.git(&["branch", "--show-current"]), "remote-only");
    }
    f.finish().await;
}

#[tokio::test]
async fn reader_can_refresh_list_and_diff_but_cannot_switch() {
    let mut f = Fixture::new().await;
    f.client = connect_as(&f.daemon, Some(json!(["workspace.read"])))
        .await
        .0;
    f.success("checkout.refresh.request", json!({})).await;
    assert_eq!(
        f.action("stash_list_request", json!({})).await["entries"],
        json!([])
    );
    assert_eq!(
        f.action(
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted"}})
        )
        .await["files"],
        json!([])
    );
    let denied = f
        .rpc(
            json!({"type":"checkout_switch_branch_request","cwd":f.repo,"branch":"main"}),
            "rpc_error",
        )
        .await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(denied["requestType"], "checkout_switch_branch_request");
    assert_eq!(f.git(&["branch", "--show-current"]), "feature");
    f.finish().await;
}

#[tokio::test]
async fn stash_includes_untracked_and_filtered_indices_are_poppable() {
    let mut f = Fixture::new().await;
    f.write("a.txt", "modified");
    f.write("new", "untracked");
    f.success("stash_save_request", json!({"branch":" feature  "}))
        .await;
    assert_eq!(f.git(&["status", "--porcelain"]), "");
    f.write("remove", "unrelated");
    f.git(&["stash", "push", "-m", "personal"]);
    let listed = f.action("stash_list_request", json!({})).await;
    assert_eq!(
        listed["entries"],
        json!([{"index":1,"message":"On feature: paseo-auto-stash: feature","isPaseo":true,"branch":"feature"}])
    );
    let all = f
        .action("stash_list_request", json!({"paseoOnly":false}))
        .await;
    assert_eq!(
        all["entries"][0],
        json!({"index":0,"message":"On feature: personal","isPaseo":false,"branch":null})
    );
    f.success("stash_pop_request", json!({"stashIndex":1}))
        .await;
    assert_eq!(
        fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "modified"
    );
    assert_eq!(fs::read_to_string(f.repo.join("new")).unwrap(), "untracked");
    assert!(f.git(&["stash", "list"]).ends_with("personal"));
    f.finish().await;
}

#[tokio::test]
async fn merge_rejects_unknown_strategy_without_moving_branches() {
    let mut f = Fixture::new().await;
    let before = f.git(&["rev-parse", "main", "feature"]);
    let failed = f
        .action(
            "checkout_merge_request",
            json!({"baseRef":"main","strategy":"rebase"}),
        )
        .await;
    assert_eq!(failed["success"], false);
    assert_eq!(failed["error"]["code"], "UNKNOWN");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("strategy")
    );
    assert_eq!(f.git(&["rev-parse", "main", "feature"]), before);
    assert_eq!(f.git(&["branch", "--show-current"]), "feature");
    f.finish().await;
}

#[tokio::test]
async fn merge_from_base_resolves_remote_tag_and_short_commit() {
    let mut f = Fixture::new().await;
    f.git(&["remote", "add", "upstream", "."]);
    f.git(&["checkout", "-b", "updates"]);
    f.git(&["commit", "--allow-empty", "-m", "remote"]);
    f.git(&["update-ref", "refs/remotes/upstream/main", "HEAD"]);
    f.git(&["commit", "--allow-empty", "-m", "tagged"]);
    f.git(&["tag", "-a", "release", "-m", "release"]);
    f.git(&["commit", "--allow-empty", "-m", "commit"]);
    let short = f.git(&["rev-parse", "--short", "HEAD"]);
    f.git(&["checkout", "feature"]);
    for (base, subject) in [
        ("upstream/main", "remote"),
        ("release", "tagged"),
        (short.as_str(), "commit"),
    ] {
        let failed = f
            .action("checkout_merge_request", json!({"baseRef":base}))
            .await;
        assert_eq!(failed["error"]["code"], "UNKNOWN", "{failed}");
        f.success("checkout_merge_from_base_request", json!({"baseRef":base}))
            .await;
        assert_eq!(f.git(&["log", "-1", "--format=%s"]), subject);
    }
    f.finish().await;
}

#[tokio::test]
async fn merge_into_base_restores_current_branch() {
    let mut f = Fixture::new().await;
    f.success(
        "checkout_merge_request",
        json!({"baseRef":"origin/main","strategy":"merge","requireCleanTarget":true}),
    )
    .await;
    assert_eq!(f.git(&["branch", "--show-current"]), "feature");
    assert_eq!(
        f.git(&["rev-parse", "main"]),
        f.git(&["rev-parse", "feature"])
    );
    f.finish().await;
}

#[tokio::test]
async fn squash_uses_base_worktree() {
    let mut f = Fixture::new().await;
    let base = f.root.path().join("base");
    f.git(&["worktree", "add", base.to_str().unwrap(), "main"]);
    f.success(
        "checkout_merge_request",
        json!({"baseRef":"main","strategy":"squash"}),
    )
    .await;
    assert_eq!(
        git(&base, &["log", "-1", "--format=%s"]),
        "Squash merge feature into main"
    );
    assert_eq!(
        fs::read_to_string(base.join("feature.txt")).unwrap(),
        "added\n"
    );
    assert_eq!(f.git(&["branch", "--show-current"]), "feature");
    assert_eq!(f.git(&["log", "-1", "--format=%s"]), "feature");
    f.finish().await;
}

#[tokio::test]
async fn merge_conflicts_abort_and_restore_both_branches() {
    let mut f = Fixture::new().await;
    f.git(&["checkout", "main"]);
    f.write("a.txt", "base\n");
    f.git(&["commit", "-am", "base change"]);
    f.git(&["checkout", "feature"]);
    f.write("a.txt", "source\n");
    f.git(&["commit", "-am", "source change"]);
    let before = f.git(&["rev-parse", "main", "feature"]);
    for (request, message) in [
        (
            "checkout_merge_request",
            "Merge conflict while merging feature into main",
        ),
        (
            "checkout_merge_from_base_request",
            "Merge conflict while merging main into feature. Please merge manually.",
        ),
    ] {
        let failed = f.action(request, json!({"baseRef":"main"})).await;
        assert_eq!(failed["success"], false);
        assert_eq!(
            failed["error"],
            json!({"code":"MERGE_CONFLICT","message":message})
        );
        assert_eq!(f.git(&["branch", "--show-current"]), "feature");
        assert_eq!(f.git(&["status", "--porcelain"]), "");
        assert!(!f.repo.join(".git/MERGE_HEAD").exists());
        assert_eq!(f.git(&["rev-parse", "main", "feature"]), before);
    }
    f.finish().await;
}

#[tokio::test]
async fn merge_from_snapshot_base_and_reject_dirty_targets() {
    let mut f = Fixture::new().await;
    f.git(&["checkout", "main"]);
    f.write("a.txt", "base\n");
    f.git(&["commit", "-am", "base change"]);
    f.git(&["checkout", "feature"]);
    f.write("dirty", "untracked");
    for (request, args) in [
        (
            "checkout_merge_request",
            json!({"baseRef":"main","requireCleanTarget":true}),
        ),
        (
            "checkout_merge_from_base_request",
            json!({"baseRef":"main"}),
        ),
    ] {
        let failed = f.action(request, args).await;
        assert_eq!(failed["success"], false);
        assert_eq!(failed["error"]["code"], "UNKNOWN");
        assert!(
            failed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("uncommitted changes"),
            "{failed}"
        );
    }
    fs::remove_file(f.repo.join("dirty")).unwrap();
    f.success("checkout_merge_from_base_request", json!({}))
        .await;
    assert_eq!(f.git(&["branch", "--show-current"]), "feature");
    assert_eq!(f.git(&["show", "HEAD:a.txt"]), "base");
    assert_eq!(f.git(&["show", "HEAD:feature.txt"]), "added");
    f.finish().await;
}

fn file<'a>(payload: &'a Value, path: &str) -> &'a Value {
    payload["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == path)
        .unwrap_or_else(|| panic!("missing {path} in {payload}"))
}

#[tokio::test]
async fn uncommitted_diff_distinguishes_edits_untracked_deletes_and_renames() {
    let mut f = Fixture::new().await;
    f.git(&["mv", "old name", "new name"]);
    f.write("a.txt", "one\nchanged\n");
    f.write("new", "untracked\nsecond\n");
    fs::remove_file(f.repo.join("remove")).unwrap();
    fs::write(f.repo.join("binary"), b"\0raw").unwrap();
    fs::write(f.repo.join("large"), vec![b'a'; 1_100_000]).unwrap();
    let changes = f
        .action(
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted"}}),
        )
        .await;
    assert_eq!(changes["error"], Value::Null);
    assert_eq!(changes["files"].as_array().unwrap().len(), 6);
    let edit = file(&changes, "a.txt");
    assert_eq!(edit["additions"].as_f64(), Some(1.0));
    assert_eq!(edit["deletions"].as_f64(), Some(1.0));
    let lines = edit["hunks"][0]["lines"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line["type"] == "add"
                && line["content"].as_str().unwrap().contains("changed"))
    );
    assert!(lines.iter().all(|line| line.get("tokens").is_none()));
    let new = file(&changes, "new");
    assert_eq!(new["isNew"], true);
    assert_eq!(new["additions"].as_f64(), Some(2.0));
    assert_eq!(new["hunks"][0]["newCount"].as_f64(), Some(2.0));
    assert_eq!(file(&changes, "remove")["isDeleted"], true);
    assert_eq!(file(&changes, "new name")["oldPath"], "old name");
    assert_eq!(file(&changes, "binary")["status"], "binary");
    assert_eq!(file(&changes, "large")["status"], "too_large");
    assert_eq!(file(&changes, "large")["hunks"], json!([]));
    f.finish().await;
}

#[tokio::test]
async fn base_and_all_compare_from_merge_base() {
    let mut f = Fixture::new().await;
    f.write("a.txt", "one   \ntwo\n");
    let ignored = f
        .action(
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted","ignoreWhitespace":true}}),
        )
        .await;
    assert_eq!(ignored["error"], Value::Null);
    assert_eq!(ignored["files"], json!([]));
    f.write("staged", "new staged file\n");
    f.git(&["add", "staged"]);
    f.write("a.txt", "unstaged edit\n");
    f.write("untracked", "untracked file\n");
    for mode in ["base", "all"] {
        let changes = f
            .action(
                "checkout.diff.get.request",
                json!({"compare":{"mode":mode,"baseRef":"main","ignoreWhitespace":true}}),
            )
            .await;
        let expected = if mode == "base" { 1 } else { 4 };
        assert_eq!(
            changes["files"].as_array().unwrap().len(),
            expected,
            "{changes}"
        );
        assert_eq!(file(&changes, "feature.txt")["isNew"], true);
    }
    f.finish().await;
}

#[tokio::test]
async fn non_repo_reads_return_empty_arrays_with_error() {
    let mut f = Fixture::new().await;
    f.repo = f.root.path().to_owned();
    for (kind, args, key) in [
        (
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted"}}),
            "files",
        ),
        ("stash_list_request", json!({}), "entries"),
    ] {
        let failed = f.action(kind, args).await;
        assert_eq!(failed[key], json!([]));
        assert_eq!(failed["error"]["code"], "NOT_GIT_REPO");
    }
    f.finish().await;
}

#[tokio::test]
async fn discard_restores_tracked_files_and_removes_new_ones() {
    let mut f = Fixture::new().await;
    let original = fs::read_to_string(f.repo.join("a.txt")).unwrap();
    f.write("a.txt", "staged\n");
    f.git(&["add", "a.txt"]);
    f.write("a.txt", "changed again\n");
    f.write("new", "untracked\n");
    f.write("added", "staged\n");
    f.git(&["add", "added"]);
    f.write("kept", "other work\n");
    f.success(
        "checkout.discard_changes.request",
        json!({"paths":["a.txt","new","added"]}),
    )
    .await;
    assert_eq!(f.git(&["status", "--porcelain"]), "?? kept");
    assert_eq!(fs::read_to_string(f.repo.join("a.txt")).unwrap(), original);

    // A rename is discarded with both of its paths, a deletion with its own.
    f.git(&["mv", "a.txt", "renamed.txt"]);
    f.success(
        "checkout.discard_changes.request",
        json!({"paths":["renamed.txt","a.txt"]}),
    )
    .await;
    f.git(&["rm", "a.txt"]);
    f.success(
        "checkout.discard_changes.request",
        json!({"paths":["a.txt"]}),
    )
    .await;
    assert_eq!(f.git(&["status", "--porcelain"]), "?? kept");

    f.client = connect_as(&f.daemon, Some(json!(["workspace.read"])))
        .await
        .0;
    let denied = f
        .rpc(
            json!({"type":"checkout.discard_changes.request","cwd":f.repo,"paths":["kept"]}),
            "rpc_error",
        )
        .await;
    assert_eq!(denied["code"], "access_denied");
    assert!(f.repo.join("kept").exists());
    f.finish().await;
}

#[tokio::test]
async fn commit_only_selected_paths_and_reject_escapes_before_staging() {
    let mut f = Fixture::new().await;
    f.write("a.txt", "staged\n");
    f.git(&["add", "a.txt"]);
    f.write("new", "selected\n");
    for invalid in [json!("../outside"), json!(f.repo.join("new"))] {
        let failed = f
            .action(
                "checkout_commit_request",
                json!({"message":"invalid","paths":["new",invalid]}),
            )
            .await;
        assert_eq!(failed["error"]["code"], "UNKNOWN");
        assert_eq!(f.git(&["diff", "--cached", "--name-only"]), "a.txt");
    }
    f.success(
        "checkout_commit_request",
        json!({"message":" selected ","addAll":true,"paths":["new"]}),
    )
    .await;
    assert_eq!(f.git(&["log", "-1", "--format=%s"]), "selected");
    assert_eq!(f.git(&["show", "HEAD:new"]), "selected");
    assert_eq!(f.git(&["show", "HEAD:a.txt"]), "one\ntwo");
    assert_eq!(f.git(&["diff", "--cached", "--name-only"]), "a.txt");
    f.finish().await;
}

#[tokio::test]
async fn aggregate_diff_limit_keeps_fitting_patches_in_path_order() {
    let mut f = Fixture::new().await;
    f.git(&["mv", "old name", "new name"]);
    f.git(&["rm", "remove"]);
    let content = "x".repeat(950_000);
    for i in 0..9 {
        f.write(&format!("part-{i}"), &content);
    }
    f.git(&["add", "part-8"]);
    let changes = f
        .action(
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted"}}),
        )
        .await;
    assert_eq!(changes["error"], Value::Null);
    assert!(changes.get("diffTooLarge").is_none());
    let files = changes["files"].as_array().unwrap();
    assert_eq!(files.len(), 11);
    for i in 0..9 {
        let part = file(&changes, &format!("part-{i}"));
        assert_eq!(part["status"], if i < 2 { "ok" } else { "too_large" });
        assert_eq!(part["hunks"] == json!([]), i >= 2);
    }
    assert_eq!(file(&changes, "remove")["status"], "ok");
    assert_eq!(file(&changes, "new name")["oldPath"], "old name");
    assert_eq!(file(&changes, "remove")["isDeleted"], true);
    assert_eq!(file(&changes, "part-8")["isNew"], true);
    assert_eq!(file(&changes, "part-8")["additions"].as_f64(), Some(1.0));
    f.finish().await;
}

#[tokio::test]
async fn structured_diff_overflow_returns_error_and_flag() {
    let mut f = Fixture::new().await;
    for name in ["many-a", "many-b"] {
        f.write(name, &"\n".repeat(480_000));
    }
    let changes = f
        .action(
            "checkout.diff.get.request",
            json!({"compare":{"mode":"uncommitted"}}),
        )
        .await;
    assert_eq!(changes["diffTooLarge"], true);
    assert_eq!(changes["error"]["message"], "Diff too large to display");
    assert_eq!(changes["files"], json!([]));
    f.finish().await;
}
