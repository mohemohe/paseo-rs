//! Workspaces without a project live in a directory the daemon makes and disposes of.
use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const CREATE: &str = "workspace.create.response";
const ARCHIVE: &str = "archive_workspace_response";
const LIST: &str = "fetch_workspaces_response";

fn registry(home: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(home.join("projects").join(file)).unwrap()).unwrap()
}

#[tokio::test]
async fn a_managed_directory_lives_and_goes_with_its_workspace() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let caps = json!({
        "owned_subscriptions":true, "workspace_archive_warnings":true, "projectless_workspaces":true
    });
    let (mut client, info) = Client::connect_with_capabilities(&daemon, None, Some(caps)).await;
    assert_eq!(info["features"]["projectlessWorkspaces"], true);
    let create = json!({"type":"workspace.create.request","source":{"kind":"managed_directory"}});
    let created = client.request(create.clone(), CREATE).await;
    let workspace = &created["workspace"];
    for field in [
        "projectId",
        "projectDisplayName",
        "projectRootPath",
        "projectKind",
    ] {
        assert!(
            workspace.get(field).is_some_and(Value::is_null),
            "{created}"
        );
    }
    assert_eq!(workspace["name"], "New workspace");
    let id = workspace["id"].as_str().unwrap();
    let directory = home.path().join("workspaces").join(id);
    assert_eq!(workspace["workspaceDirectory"], directory.to_str().unwrap());
    assert!(directory.is_dir());
    let record = registry(home.path(), "workspaces.v2.json")[0].clone();
    assert_eq!(record["projectId"], Value::Null);
    assert_eq!(record["isPaseoOwnedDirectory"], true);
    assert!(!home.path().join("projects/workspaces.json").exists());

    let list = json!({"type":"fetch_workspaces_request"});
    let listed = client.request(list.clone(), LIST).await;
    assert_eq!(listed["entries"][0]["id"], id);

    // A client from before null projects never hears of it.
    let (mut old, _) = Client::connect_with_options(&daemon, None, true).await;
    assert_eq!(old.request(list, LIST).await["entries"], json!([]));
    let refused = old.request(create, CREATE).await;
    assert!(refused["workspace"].is_null(), "{refused}");
    assert_eq!(
        refused["error"],
        "Projectless workspaces require a newer client"
    );

    let project = client
        .request(
            json!({"type":"project.add.request","cwd":directory}),
            "project.add.response",
        )
        .await;
    assert_eq!(
        project["error"],
        "Cannot add a Paseo-managed workspace directory as a project"
    );

    fs::write(directory.join("notes"), "one").unwrap();
    let mut archive = json!({"type":"archive_workspace_request","workspaceId":id});
    let blocked = client.request(archive.clone(), ARCHIVE).await;
    assert_eq!(
        blocked["warnings"],
        json!([{
            "code":"directory.not_empty",
            "message":"This workspace's folder contains 1 item that will be permanently deleted.",
            "params":{"entries":1}
        }]),
        "{blocked}"
    );
    archive["force"] = json!(true);
    let archived = client.request(archive, ARCHIVE).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert!(!directory.exists());

    let inspect = json!({"type":"workspace.recovery.inspect.request","workspaceId":id});
    let state = client
        .request(inspect, "workspace.recovery.inspect.response")
        .await;
    assert_eq!(state["state"]["action"], "recreate_directory", "{state}");
    let restore = json!({"type":"workspace.recovery.restore.request","workspaceId":id});
    let restored = client
        .request(restore, "workspace.recovery.restore.response")
        .await;
    assert_eq!(restored["accepted"], true, "{restored}");
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_older_registry_is_copied_once() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let source = json!({"kind":"directory","path":project.path()});
    let create = json!({"type":"workspace.create.request","source":source});
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert!(client.request(create, CREATE).await["error"].is_null());
    daemon.shutdown().await.unwrap();
    // What a daemon from before the new file leaves behind.
    let projects = home.path().join("projects");
    let (old, new) = (
        projects.join("workspaces.json"),
        projects.join("workspaces.v2.json"),
    );
    fs::rename(&new, &old).unwrap();
    let before = fs::read(&old).unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let list = json!({"type":"fetch_workspaces_request"});
    let listed = client.request(list.clone(), LIST).await;
    let id = &listed["entries"][0]["id"];
    assert!(id.is_string(), "{listed}");
    let archive = json!({"type":"archive_workspace_request","workspaceId":id});
    let archived = client.request(archive, ARCHIVE).await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    daemon.shutdown().await.unwrap();
    assert_eq!(fs::read(&old).unwrap(), before);

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(client.request(list, LIST).await["entries"], json!([]));
    daemon.shutdown().await.unwrap();
}
