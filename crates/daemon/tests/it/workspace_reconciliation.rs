//! The daemon follows what happens to directories outside Paseo.
use crate::workspace_rpc::{Client, start};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::time::Duration;

const LIST: &str = "fetch_workspaces_response";

fn git(cwd: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
}

async fn connect(daemon: &DaemonHandle) -> Client {
    let caps = json!({"owned_subscriptions":true, "projectless_workspaces":true});
    Client::connect_with_capabilities(daemon, None, Some(caps))
        .await
        .0
}

async fn create(client: &mut Client, source: Value) -> Value {
    let request = json!({"type":"workspace.create.request","source":source});
    let created = client.request(request, "workspace.create.response").await;
    assert!(created["error"].is_null(), "{created}");
    created["workspace"].clone()
}

async fn update(client: &mut Client, wanted: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let update = client.event("workspace_update").await;
            if wanted(&update) {
                return update;
            }
        }
    })
    .await
    .expect("workspace update")
}

#[tokio::test]
async fn git_init_changes_projects_and_workspaces() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    // A repository around the home is not the one of its managed directories.
    git(home.path(), &["init", "-q", "-b", "outer"]);
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon).await;
    client
        .request(
            json!({"type":"session.events.set_subscription.request","events":["project.update"]}),
            "session.events.set_subscription.response",
        )
        .await;
    let added = client
        .request(
            json!({"type":"project.add.request","cwd":root}),
            "project.add.response",
        )
        .await;
    assert_eq!(added["project"]["projectKind"], "non_git", "{added}");
    let id = &added["project"]["projectId"];
    let managed = create(&mut client, json!({"kind":"managed_directory"})).await;
    client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            LIST,
        )
        .await;

    git(&root, &["init", "-q", "-b", "main"]);
    let project = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let update = client.event("project.update").await;
            if update["project"]["projectKind"] == "git" {
                return update["project"].clone();
            }
        }
    })
    .await
    .expect("the project becomes a git project");
    assert_eq!(&project["projectId"], id);
    assert!(project["projectKey"].is_string(), "{project}");

    let directory = Path::new(managed["workspaceDirectory"].as_str().unwrap());
    git(directory, &["init", "-q", "-b", "trunk"]);
    let changed = update(&mut client, |update| {
        update["workspace"]["workspaceKind"] == "local_checkout"
    })
    .await;
    assert_eq!(changed["workspace"]["id"], managed["id"]);
    assert!(changed["workspace"]["projectId"].is_null(), "{changed}");
    fs::remove_dir_all(directory.join(".git")).unwrap();
    update(&mut client, |update| {
        update["workspace"]["workspaceKind"] == "directory"
            && update["workspace"]["id"] == managed["id"]
    })
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_deleted_directory_archives_its_workspace() {
    let home = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    let volumes = volumes.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon).await;
    let mut ids = Vec::new();
    let mut directories = Vec::new();
    for name in ["present", "unmounted"] {
        let root = volumes.join(name);
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let kept = create(&mut client, json!({"kind":"directory","path":root})).await;
        let source = json!({"kind":"directory","path":nested,"projectId":kept["projectId"]});
        ids.push(create(&mut client, source).await["id"].clone());
        ids.push(kept["id"].clone());
        directories.push(root);
    }
    let managed = create(&mut client, json!({"kind":"managed_directory"})).await;
    daemon.shutdown().await.unwrap();

    fs::remove_dir(directories[0].join("nested")).unwrap();
    fs::remove_dir_all(&directories[1]).unwrap();
    fs::remove_dir(managed["workspaceDirectory"].as_str().unwrap()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon).await;
    let mut left: Vec<Value> = Vec::new();
    for _ in 0..200 {
        let listed = client
            .request(json!({"type":"fetch_workspaces_request"}), LIST)
            .await;
        left = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].clone())
            .collect();
        if left.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Nothing is known about a workspace whose whole project is out of reach.
    left.sort_by_key(Value::to_string);
    let mut expected = ids[1..].to_vec();
    expected.sort_by_key(Value::to_string);
    assert_eq!(left, expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_checkout_is_still_observed_after_another_workspace_is_archived() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = [
        "-c",
        "user.name=Paseo Test",
        "-c",
        "user.email=paseo@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ];
    git(repo.path(), &commit);
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon).await;
    create(&mut client, json!({"kind":"directory","path":repo.path()})).await;
    let other = create(&mut client, json!({"kind":"directory","path":other.path()})).await;
    client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            LIST,
        )
        .await;
    client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":other["id"]}),
            "archive_workspace_response",
        )
        .await;
    // The observer needs a moment to notice that it was told to stop.
    tokio::time::sleep(Duration::from_secs(2)).await;
    git(repo.path(), &["checkout", "-q", "-b", "later"]);
    update(&mut client, |update| {
        update["workspace"]["gitRuntime"]["currentBranch"] == "later"
    })
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_page_for_an_older_client_does_not_count_hidden_workspaces() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = connect(&daemon).await;
    let shown = create(
        &mut client,
        json!({"kind":"directory","path":project.path()}),
    )
    .await;
    for _ in 0..2 {
        create(&mut client, json!({"kind":"managed_directory"})).await;
    }
    let (mut old, _) = Client::connect_with_options(&daemon, None, true).await;
    let listed = old
        .request(
            json!({"type":"fetch_workspaces_request","page":{"limit":1}}),
            LIST,
        )
        .await;
    assert_eq!(listed["entries"][0]["id"], shown["id"], "{listed}");
    assert_eq!(listed["pageInfo"]["hasMore"], false, "{listed}");
    daemon.shutdown().await.unwrap();
}
