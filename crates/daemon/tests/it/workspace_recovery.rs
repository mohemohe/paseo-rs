use crate::workspace_rpc::{Client, start};
use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
use paseo_core::registry::{ProjectRegistry, RegistryPaths};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

trait RecoveryClient {
    async fn create(&mut self, source: Value) -> Value;
    async fn archive(&mut self, id: &Value) -> Value;
    async fn archives(&mut self, options: Value) -> Value;
    async fn inspect(&mut self, id: &Value) -> Value;
    async fn restore(&mut self, id: &Value) -> Value;
}

impl RecoveryClient for Client {
    async fn create(&mut self, source: Value) -> Value {
        let reply = self
            .request(
                json!({"type":"workspace.create.request","source":source}),
                "workspace.create.response",
            )
            .await;
        assert!(reply["error"].is_null(), "{reply}");
        reply["workspace"].clone()
    }
    async fn archive(&mut self, id: &Value) -> Value {
        let reply = self
            .request(
                json!({"type":"archive_workspace_request","workspaceId":id}),
                "archive_workspace_response",
            )
            .await;
        assert!(reply["archivedAt"].is_string(), "{reply}");
        reply
    }
    async fn archives(&mut self, mut options: Value) -> Value {
        options["type"] = json!("workspace.archive.list.request");
        self.request(options, "workspace.archive.list.response")
            .await
    }
    async fn inspect(&mut self, id: &Value) -> Value {
        let reply = self
            .request(
                json!({"type":"workspace.recovery.inspect.request","workspaceId":id}),
                "workspace.recovery.inspect.response",
            )
            .await;
        assert_eq!(&reply["state"]["workspaceId"], id);
        reply["state"].clone()
    }
    async fn restore(&mut self, id: &Value) -> Value {
        let reply = self
            .request(
                json!({"type":"workspace.recovery.restore.request","workspaceId":id}),
                "workspace.recovery.restore.response",
            )
            .await;
        assert_eq!(&reply["workspaceId"], id);
        reply
    }
}

#[tokio::test]
async fn directory_history_and_recovery_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(
        client.inspect(&json!("missing")).await["reason"],
        "workspace_not_found"
    );
    let workspace = client
        .create(json!({"kind":"directory","path":dir.path()}))
        .await;
    let id = &workspace["id"];
    let active = client.inspect(id).await;
    assert_eq!(active["reason"], "workspace_not_archived");
    let rejected = client.restore(id).await;
    assert_eq!(rejected["accepted"], false);
    assert_eq!(rejected["error"], active["message"]);
    daemon.shutdown().await.unwrap();

    let mut agent = StoredAgentRecord::minimal(
        "history",
        "claude",
        workspace["workspaceDirectory"].as_str().unwrap(),
        "2026-01-01T00:00:00.000Z",
    );
    agent.workspace_id = Some(id.as_str().unwrap().to_owned());
    AgentStorage::new(home.path().join("agents"))
        .upsert(agent)
        .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client.archive(id).await;
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let history = client
        .request(
            json!({"type":"fetch_agent_history_request"}),
            "fetch_agent_history_response",
        )
        .await;
    assert_eq!(
        &history["entries"][0]["agent"]["workspaceId"], id,
        "{history}"
    );
    let archives = client.archives(json!({"limit":1})).await;
    assert_eq!(
        archives["workspaces"][0]["agents"],
        json!([{"id":"history","title":null,"provider":"claude"}])
    );
    let state = client.inspect(id).await;
    assert_eq!(state["kind"], "recoverable");
    assert_eq!(state["action"], "unarchive");
    let listed = client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(listed["entries"], json!([]));
    let reply = client.restore(id).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(
        &client.event("workspace_update").await["workspace"]["id"],
        id
    );
    let listed = client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(&listed["entries"][0]["id"], id);
    let agents = client
        .request(
            json!({"type":"fetch_agents_request","scope":"active"}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(agents["entries"][0]["agent"]["id"], "history", "{agents}");
    client.archive(id).await;
    dir.close().unwrap();
    assert_eq!(
        client.inspect(id).await["reason"],
        "workspace_directory_missing"
    );
    daemon.shutdown().await.unwrap();

    let projects = ProjectRegistry::new(RegistryPaths::new(home.path()).projects_file);
    assert!(
        projects
            .remove(workspace["projectId"].as_str().unwrap())
            .unwrap()
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(client.inspect(id).await["reason"], "project_not_found");
    assert_eq!(
        client.archives(json!({"limit":1})).await["workspaces"],
        json!([])
    );
    daemon.shutdown().await.unwrap();
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(path: &Path) {
    git(
        path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "root",
        ],
    );
}

fn repository() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    commit(repo.path());
    repo
}

async fn assert_teardown_removes_checkout(command: &str, dirty: bool) {
    let repo = repository();
    std::fs::write(
        repo.path().join("paseo.json"),
        json!({"worktree":{"teardown":command}}).to_string(),
    )
    .unwrap();
    git(repo.path(), &["add", "paseo.json"]);
    commit(repo.path());
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let ws = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"cleanup"}))
        .await;
    let root = Path::new(ws["workspaceDirectory"].as_str().unwrap());
    if dirty {
        std::fs::write(root.join("generated"), "output").unwrap();
    }
    let reply = client.archive(&ws["id"]).await;
    assert_eq!(reply["removedDirectory"], true, "{reply}");
    assert!(!root.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn teardown_cleans_generated_files_before_nonforced_removal() {
    assert_teardown_removes_checkout("rm generated", true).await;
}

#[tokio::test]
async fn teardown_discards_both_output_streams_at_spawn() {
    // A capture pipe would fail the character-device checks.
    assert_teardown_removes_checkout(
        "test -c /dev/fd/1 && test -c /dev/fd/2 && echo out && echo err >&2",
        false,
    )
    .await;
}

#[tokio::test]
async fn recovery_fetches_deleted_branch_from_origin_before_base_fallback() {
    let repo = repository();
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--bare"]);
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let ws = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"remote-topic"}))
        .await;
    let root = Path::new(ws["workspaceDirectory"].as_str().unwrap());
    commit(root);
    let sha = git(root, &["rev-parse", "HEAD"]);
    git(
        root,
        &["push", remote.path().to_str().unwrap(), "remote-topic"],
    );
    assert_eq!(client.archive(&ws["id"]).await["removedDirectory"], true);
    git(repo.path(), &["branch", "-D", "remote-topic"]);
    git(
        repo.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let reply = client.restore(&ws["id"]).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(git(root, &["branch", "--show-current"]), "remote-topic");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), sha);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn worktree_branch_deleted_branch_and_detached_commit() {
    let repo = repository();
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let ws = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"recover"}))
        .await;
    let id = &ws["id"];
    let root = Path::new(ws["workspaceDirectory"].as_str().unwrap());
    let branch = git(root, &["branch", "--show-current"]);
    assert_eq!(client.archive(id).await["removedDirectory"], true);
    assert!(!root.exists());
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let state = client.inspect(id).await;
    assert_eq!(state["action"], "restore");
    assert_eq!(state["branch"], branch);
    let reply = client.restore(id).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(git(root, &["branch", "--show-current"]), branch);

    assert_eq!(client.archive(id).await["removedDirectory"], true);
    git(repo.path(), &["branch", "-D", &branch]);
    let reply = client.restore(id).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    let new_branch = git(root, &["branch", "--show-current"]);
    assert_eq!(new_branch.strip_prefix("restored/").unwrap().len(), 8);
    assert_eq!(
        git(root, &["rev-parse", "HEAD"]),
        git(repo.path(), &["rev-parse", "main"])
    );

    git(root, &["checkout", "--detach"]);
    commit(root);
    let sha = git(root, &["rev-parse", "HEAD"]);
    assert_eq!(client.archive(id).await["removedDirectory"], true);
    assert!(client.inspect(id).await["branch"].is_null());
    let reply = client.restore(id).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), sha);
    assert_eq!(client.archive(id).await["removedDirectory"], true);
    repo.close().unwrap();
    assert_eq!(
        client.inspect(id).await["reason"],
        "project_directory_missing"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_list_survives_restart_and_filters_before_limiting() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let directory = client
        .create(json!({"kind":"directory","path":dir.path()}))
        .await;
    let first = client.archive(&directory["id"]).await;
    let tree = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"recently"}))
        .await;
    let second = client.archive(&tree["id"]).await;
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let row = |ws: &Value, archive: &Value| {
        json!({
            "workspaceId":ws["id"], "projectId":ws["projectId"], "projectName":ws["projectDisplayName"],
            "name":ws["name"], "branch":ws["branch"], "archivedAt":archive["archivedAt"], "agents":[]
        })
    };
    let older = row(&directory, &first);
    let newer = row(&tree, &second);
    let listed = client.archives(json!({"limit":2})).await;
    assert_eq!(listed["workspaces"], json!([newer, older]));
    assert_eq!(listed["hasMore"], false);
    let page = client.archives(json!({"limit":1})).await;
    assert_eq!(page["workspaces"], json!([newer]));
    assert_eq!(page["hasMore"], true);
    let filtered = client
        .archives(json!({"limit":1,"workspaceId":directory["id"]}))
        .await;
    assert_eq!(filtered["workspaces"], json!([older]));
    assert_eq!(filtered["hasMore"], false);
    let searched = client
        .archives(json!({"limit":1,"query":"  RECNETLY "}))
        .await;
    assert_eq!(searched["workspaces"], json!([newer]));
    assert_eq!(searched["hasMore"], false);
    assert_eq!(client.restore(&tree["id"]).await["accepted"], true);
    let remaining = client.archives(json!({"limit":1})).await;
    assert_eq!(remaining["workspaces"], json!([older]));
    assert_eq!(remaining["hasMore"], false);
    daemon.shutdown().await.unwrap();
}
