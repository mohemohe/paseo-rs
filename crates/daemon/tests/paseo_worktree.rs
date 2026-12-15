#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn repository(worktree: Value) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    fs::write(
        repo.path().join("paseo.json"),
        json!({"worktree":worktree}).to_string(),
    )
    .unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "paseo.json"],
        &["commit", "-m", "init"],
    ] {
        git(repo.path(), args);
    }
    repo
}

async fn create(client: &mut Client, cwd: &Path, slug: &str) -> Value {
    let reply = client
        .request(
            json!({"type":"create_paseo_worktree_request","cwd":cwd,"action":"branch-off",
            "refName":"main","worktreeSlug":slug}),
            "create_paseo_worktree_response",
        )
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    assert_eq!(reply.get("setupTerminalId"), Some(&Value::Null));
    let workspace = &reply["workspace"];
    assert!(workspace["id"].is_string(), "{reply}");
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert!(path.is_dir());
    assert_eq!(git(path, &["branch", "--show-current"]), slug);
    workspace.clone()
}

#[tokio::test]
async fn lists_owned_worktrees_for_one_repo_and_rejects_non_git_cwd() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({}));
    let external = home.path().join("external");
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "-b",
            "outside",
            external.to_str().unwrap(),
        ],
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let first = create(&mut client, repo.path(), "first").await;
    let second = create(&mut client, repo.path(), "second").await;

    let reply = client
        .request(
            json!({"type":"paseo_worktree_list_request","repoRoot":repo.path(),"cwd":home.path()}),
            "paseo_worktree_list_response",
        )
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let entries = reply["worktrees"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{reply}");
    let head = git(repo.path(), &["rev-parse", "HEAD"]);
    for (slug, workspace) in [("first", first), ("second", second)] {
        let entry = entries
            .iter()
            .find(|entry| entry["branchName"] == slug)
            .unwrap();
        assert_eq!(entry["worktreePath"], workspace["workspaceDirectory"]);
        assert_eq!(entry["head"], head);
        assert!(entry["createdAt"].as_str().is_some_and(|s| !s.is_empty()));
    }
    let failed = client
        .request(
            json!({"type":"paseo_worktree_list_request","cwd":home.path()}),
            "paseo_worktree_list_response",
        )
        .await;
    assert_eq!(failed["error"]["code"], "NOT_GIT_REPO", "{failed}");
    assert_eq!(failed["worktrees"], json!([]));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn registered_checkout_remains_owned_after_root_change() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({}));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let first = create(&mut client, repo.path(), "original").await;
    let path = Path::new(first["workspaceDirectory"].as_str().unwrap());
    fs::write(
        home.path().join("config.json"),
        r#"{"worktrees":{"root":"relocated"}}"#,
    )
    .unwrap();
    let reopened = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":path}}),
            "workspace.create.response",
        )
        .await;
    let records: Vec<Value> =
        serde_json::from_slice(&fs::read(home.path().join("projects/workspaces.json")).unwrap())
            .unwrap();
    let record = records
        .iter()
        .find(|record| record["workspaceId"] == reopened["workspace"]["id"])
        .unwrap();
    assert_eq!(record["isPaseoOwnedWorktree"], true, "{record}");
    let next = create(&mut client, path, "next").await;
    assert!(
        Path::new(next["workspaceDirectory"].as_str().unwrap())
            .canonicalize()
            .unwrap()
            .starts_with(home.path().canonicalize().unwrap().join("relocated"))
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn worktree_scope_archives_both_workspaces_sharing_the_checkout() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({}));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = create(&mut client, repo.path(), "shared").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    let other = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":path}}),
            "workspace.create.response",
        )
        .await;
    assert!(other["workspace"]["id"].is_string(), "{other}");
    assert_ne!(other["workspace"]["id"], workspace["id"]);

    let reply = client
        .request(
            json!({"type":"paseo_worktree_archive_request","scope":"worktree","worktreePath":path}),
            "paseo_worktree_archive_response",
        )
        .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["removedDirectory"], true, "{reply}");
    assert!(!path.exists());
    let records: Vec<Value> =
        serde_json::from_slice(&fs::read(home.path().join("projects/workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|record| record["archivedAt"].is_string()),
        "{records:?}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn custom_root_runs_setup_and_teardown_before_removal() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"worktrees":{"root":"custom/checkouts"}}"#,
    )
    .unwrap();
    let repo = repository(json!({
        "setup": "echo ready > generated",
        "teardown": [
            r#"test -f "$PASEO_WORKTREE_PATH/generated" && mv generated "$PASEO_SOURCE_CHECKOUT_PATH/marker""#,
            r#"echo "$PASEO_BRANCH_NAME" >> "$PASEO_ROOT_PATH/marker""#
        ]
    }));
    // Setup output is ignored so the normal clean-checkout preflight succeeds.
    fs::write(repo.path().join(".git/info/exclude"), "generated\n").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client.request(
        json!({"type":"session.events.set_subscription.request","events":["workspace_setup_progress"]}),
        "session.events.set_subscription.response",
    ).await;
    let workspace = create(&mut client, repo.path(), "topic").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert!(
        path.canonicalize()
            .unwrap()
            .starts_with(home.path().canonicalize().unwrap().join("custom/checkouts"))
    );
    loop {
        let progress = client.event("workspace_setup_progress").await;
        assert_eq!(progress["workspaceId"], workspace["id"]);
        if progress["status"] != "running" {
            assert_eq!(progress["status"], "completed", "{progress}");
            break;
        }
    }
    assert!(path.join("generated").exists());
    let reply = client
        .request(
            json!({"type":"paseo_worktree_archive_request","workspaceId":workspace["id"]}),
            "paseo_worktree_archive_response",
        )
        .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["removedDirectory"], true, "{reply}");
    assert!(!path.exists());
    assert_eq!(
        fs::read_to_string(repo.path().join("marker")).unwrap(),
        "ready\ntopic\n"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_config_archives_workspace_but_keeps_clean_worktree() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({}));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = create(&mut client, repo.path(), "malformed").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    fs::write(path.join("paseo.json"), "{").unwrap();
    git(path, &["commit", "-am", "Malformed config"]);
    assert_eq!(git(path, &["status", "--porcelain"]), "");

    let reply = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":workspace["id"]}),
            "archive_workspace_response",
        )
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    assert!(reply["archivedAt"].is_string(), "{reply}");
    assert_eq!(reply["removedDirectory"], false, "{reply}");
    assert_eq!(reply["directoryLeftBehind"]["path"], json!(path), "{reply}");
    assert!(
        reply["directoryLeftBehind"]["reason"].is_string(),
        "{reply}"
    );
    assert!(path.is_dir());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_teardown_keeps_directory_even_when_forced() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({
        "teardown": ["touch attempted && exit 7", "touch unexpected"]
    }));
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = create(&mut client, repo.path(), "keep").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    let reply = client
        .request(
            json!({"type":"paseo_worktree_archive_request","repoRoot":repo.path(),
                "branchName":"keep","force":true}),
            "paseo_worktree_archive_response",
        )
        .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["removedDirectory"], false, "{reply}");
    assert!(reply.get("directoryLeftBehind").is_none(), "{reply}");
    assert!(path.join("attempted").exists());
    assert!(!path.join("unexpected").exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn checkout_uses_existing_branch_and_timeout_stops_teardown() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository(json!({
        "teardownTimeoutMs": 250,
        "teardown": ["touch started; sleep 2", "touch unexpected"]
    }));
    git(repo.path(), &["branch", "existing"]);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({"type":"create_paseo_worktree_request","cwd":repo.path(),"action":"checkout",
            "refName":"existing","worktreeSlug":"check-existing"}),
            "create_paseo_worktree_response",
        )
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    let path = Path::new(created["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(path, &["branch", "--show-current"]), "existing");
    let reply = client
        .request(
            json!({"type":"paseo_worktree_archive_request","worktreePath":path,"force":true}),
            "paseo_worktree_archive_response",
        )
        .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["removedDirectory"], false, "{reply}");
    assert!(path.join("started").exists());
    assert!(!path.join("unexpected").exists());
    daemon.shutdown().await.unwrap();
}
