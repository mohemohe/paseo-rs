#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

const RESPONSE: &str = "workspace.base_branch.set.response";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn repository() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "test@example.com"]);
    git(repo.path(), &["config", "user.name", "Test"]);
    git(repo.path(), &["commit", "--allow-empty", "-m", "init"]);
    repo
}

async fn create(client: &mut Client, source: Value) -> Value {
    let created = client
        .request(
            json!({"type":"workspace.create.request","source":source}),
            "workspace.create.response",
        )
        .await;
    assert!(created["workspace"]["id"].is_string(), "{created}");
    created["workspace"].clone()
}

fn change(id: &Value, base: &str) -> Value {
    json!({"type":"workspace.base_branch.set.request","workspaceId":id,"baseRef":base})
}

async fn rejected(client: &mut Client, id: &Value, base: &str, error: &str) {
    let response = client.request(change(id, base), RESPONSE).await;
    assert_eq!(response["workspaceId"], *id);
    assert_eq!(response["accepted"], false, "{response}");
    assert_eq!(response.get("baseRef"), Some(&Value::Null));
    assert_eq!(response["error"], error);
}

#[tokio::test]
async fn changes_worktree_base_in_metadata_descriptor_and_subscription() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let workspace = create(
        &mut writer,
        json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"topic"}),
    )
    .await;
    let id = &workspace["id"];
    let root = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    let git_dir = git(root, &["rev-parse", "--absolute-git-dir"]);
    let path = Path::new(&git_dir).join("paseo/worktree.json");
    let mut expected: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    expected["extra"] = json!({"preserve":true});
    fs::write(&path, expected.to_string()).unwrap();

    git(root, &["branch", "release"]);
    git(
        root,
        &["remote", "add", "origin", repo.path().to_str().unwrap()],
    );
    git(root, &["commit", "--allow-empty", "-m", "topic commit"]);
    let remote = "refs/remotes/origin/release";
    git(root, &["update-ref", remote, "HEAD"]);
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let request = change(id, "release");
    assert_eq!(
        reader.request(request.clone(), "rpc_error").await["code"],
        "access_denied"
    );
    rejected(&mut writer, id, "missing", "Base branch not found: missing").await;
    rejected(&mut writer, id, "  ", "Base branch is required").await;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        expected
    );

    reader
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    reader.request(
        json!({"type":"session.events.set_subscription.request","events":["checkout_status_update"]}),
        "session.events.set_subscription.response",
    ).await;
    let response = writer.request(request, RESPONSE).await;
    assert_eq!(response["workspaceId"], *id);
    assert_eq!(response["accepted"], true, "{response}");
    assert_eq!(response.get("error"), Some(&Value::Null));
    assert_eq!(response["baseRef"], remote);
    expected["baseRefName"] = json!("release");
    expected["baseRef"] = json!(remote);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        expected
    );
    assert_eq!(git(root, &["branch", "--show-current"]), "topic");
    let fetched = reader
        .request(
            json!({"type":"fetch_workspace_request","workspaceId":id}),
            "fetch_workspace_response",
        )
        .await;
    assert_eq!(fetched["workspace"]["baseBranch"], remote);
    loop {
        let event = reader.event("workspace_update").await;
        if event["workspace"]["id"] == *id && event["workspace"]["baseBranch"] == remote {
            break;
        }
    }
    loop {
        let status = reader.event("checkout_status_update").await;
        if status["cwd"] == workspace["workspaceDirectory"] && status["baseRef"] == "release" {
            assert_eq!(status["baseRefExact"], remote);
            assert_eq!(status["aheadBehind"]["ahead"].as_f64(), Some(0.0));
            break;
        }
    }
    let local = "refs/heads/release";
    assert_eq!(
        writer.request(change(id, local), RESPONSE).await["baseRef"],
        local
    );
    let status = writer
        .request(
            json!({"type":"checkout_status_request","cwd":root}),
            "checkout_status_response",
        )
        .await;
    assert_eq!(status["baseRef"], "release");
    assert_eq!(status["baseRefExact"], local);
    assert_eq!(status["aheadBehind"]["ahead"].as_f64(), Some(1.0));
    fs::remove_file(path).unwrap();
    rejected(
        &mut writer,
        id,
        "main",
        "Cannot change base: missing worktree metadata",
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_main_checkout_and_missing_workspace() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let workspace = create(&mut writer, json!({"kind":"directory","path":repo.path()})).await;
    rejected(
        &mut writer,
        &workspace["id"],
        "main",
        "Workspace is not a Paseo worktree",
    )
    .await;
    rejected(
        &mut writer,
        &json!("missing"),
        "main",
        "Workspace is unavailable",
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_rpc_routes_return_correlated_responses() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for (query, response) in [
        (
            json!({"type":"validate_branch_request","cwd":home.path(),"branchName":"main"}),
            "validate_branch_response",
        ),
        (
            json!({"type":"read_project_config_request","repoRoot":home.path()}),
            "read_project_config_response",
        ),
        (
            json!({"type":"workspace.script.list.request","workspaceId":"missing"}),
            "workspace.script.list.response",
        ),
        (
            json!({"type":"workspace.recovery.inspect.request","workspaceId":"missing"}),
            "workspace.recovery.inspect.response",
        ),
    ] {
        let payload = client.request(query, response).await;
        let frame = json!({"type":"session","message":{"type":response,"payload":payload}});
        paseo_protocol::decode_ws_outbound(&frame.to_string()).unwrap();
    }
    daemon.shutdown().await.unwrap();
}
