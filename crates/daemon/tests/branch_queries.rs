#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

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

#[tokio::test]
async fn validate_local_remote_missing_and_invalid() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    git(
        repo.path(),
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for (name, resolved, remote) in [
        ("main", Some("main"), false),
        ("refs/remotes/origin/topic", Some("origin/topic"), true),
        ("missing", None, false),
    ] {
        let response = client
            .request(
                json!({"type":"validate_branch_request","cwd":repo.path(),"branchName":name}),
                "validate_branch_response",
            )
            .await;
        assert_eq!(response["error"], Value::Null, "{response}");
        assert_eq!(response["exists"], resolved.is_some());
        assert_eq!(response["resolvedRef"], json!(resolved));
        assert_eq!(response["isRemote"], remote);
    }
    let response = client
        .request(
            json!({"type":"validate_branch_request","cwd":repo.path(),"branchName":"bad..ref"}),
            "validate_branch_response",
        )
        .await;
    assert_eq!(response["error"], "Invalid branch: bad..ref");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn merged_and_exact_suggestions() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let cwd = repo.path();
    for name in ["origin/main", "origin/domain", "other/main"] {
        git(
            cwd,
            &["update-ref", &format!("refs/remotes/{name}"), "HEAD"],
        );
    }
    git(cwd, &["commit", "--allow-empty", "-m", "ahead"]);
    let date = git(cwd, &["log", "-1", "--format=%ct"])
        .parse::<i64>()
        .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut request =
        json!({"type":"branch_suggestions_request","cwd":cwd,"query":"origin/MAI","limit":1});
    let response = client
        .request(request.clone(), "branch_suggestions_response")
        .await;
    assert_eq!(response["branches"], json!(["main"]), "{response}");
    assert_eq!(
        response["branchDetails"],
        json!([{"name":"main","committerDate":date,"hasLocal":true,"hasRemote":true,"localAhead":1,"localBehind":0}])
    );
    request["limit"] = json!(10);
    let response = client
        .request(request.clone(), "branch_suggestions_response")
        .await;
    assert_eq!(response["branches"], json!(["main", "domain"]));
    assert_eq!(response["branchDetails"][1]["hasLocal"], false);
    request["refMode"] = json!("exact");
    request["query"] = json!("other/");
    let response = client.request(request, "branch_suggestions_response").await;
    assert_eq!(response["branches"], json!(["refs/remotes/other/main"]));
    assert_eq!(response["branchDetails"][0]["hasRemote"], true);
    assert!(response["branchDetails"][0].get("localAhead").is_none());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_directory_matches() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let cwd = repo.path();
    fs::create_dir_all(cwd.join("src/Example")).unwrap();
    fs::write(cwd.join("src/Example.rs"), "").unwrap();
    fs::write(cwd.join("src/OtherExample.rs"), "").unwrap();
    fs::write(cwd.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir_all(cwd.join("ignored/Example")).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut request = json!({"type":"directory_suggestions_request","cwd":cwd,"query":"xmpl","matchMode":"fuzzy"});
    let response = client
        .request(request.clone(), "directory_suggestions_response")
        .await;
    assert_eq!(
        response["directories"],
        json!(["src/Example"]),
        "{response}"
    );
    assert_eq!(
        response["entries"],
        json!([{"path":"src/Example","kind":"directory"}])
    );
    request["includeFiles"] = json!(true);
    request["includeDirectories"] = json!(false);
    request["matchMode"] = json!("suffix");
    request["query"] = json!("example.rs");
    let response = client
        .request(request, "directory_suggestions_response")
        .await;
    assert_eq!(response["directories"], json!([]));
    assert_eq!(
        response["entries"],
        json!([{"path":"src/Example.rs","kind":"file"}])
    );
    daemon.shutdown().await.unwrap();
}
