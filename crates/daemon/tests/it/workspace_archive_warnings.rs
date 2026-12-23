//! What an archive would lose, asked and shown before anything changes.
use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const INSPECT: &str = "workspace.archive.inspect.response";
const ARCHIVE: &str = "archive_workspace_response";

fn git(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
}

async fn worktree(client: &mut Client, source: Value) -> Value {
    let reply = client
        .request(
            json!({"type":"workspace.create.request","source":source}),
            "workspace.create.response",
        )
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    reply["workspace"].clone()
}

#[tokio::test]
async fn uncommitted_changes_block_an_archive_and_a_project_removal_until_forced() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    git(repo.path(), &["commit", "--allow-empty", "-m", "first"]);
    let daemon = start(home.path()).await;
    let caps = json!({"owned_subscriptions":true,"workspace_archive_warnings":true});
    let (mut client, info) = Client::connect_with_capabilities(&daemon, None, Some(caps)).await;
    assert_eq!(info["features"]["workspaceArchiveWarnings"], true);
    let first = worktree(
        &mut client,
        json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"first"}),
    )
    .await;
    let path = Path::new(first["workspaceDirectory"].as_str().unwrap()).to_owned();
    let sibling = worktree(&mut client, json!({"kind":"directory","path":path})).await;
    let clean = worktree(
        &mut client,
        json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"clean"}),
    )
    .await;
    fs::write(path.join("notes"), "one\ntwo\n").unwrap();

    // The worktree goes with the last workspace that uses it.
    let inspect =
        |ids: Value| json!({"type":"workspace.archive.inspect.request","workspaceIds":ids});
    let alone = client.request(inspect(json!([first["id"]])), INSPECT).await;
    assert_eq!(alone["results"][0]["warnings"], json!([]), "{alone}");
    let both = client
        .request(
            inspect(json!([first["id"], sibling["id"], clean["id"], "missing"])),
            INSPECT,
        )
        .await;
    let expected = json!([{
        "code":"worktree.uncommitted_changes",
        "message":"1 file has uncommitted changes that will be deleted.",
        "params":{"files":1,"additions":2,"deletions":0}
    }]);
    assert_eq!(both["results"][0]["warnings"], expected, "{both}");
    assert_eq!(both["results"][2]["warnings"], json!([]));
    assert_eq!(both["results"][3]["error"], "Workspace not found: missing");

    let archive = |id: &Value| json!({"type":"archive_workspace_request","workspaceId":id});
    let archived = client.request(archive(&sibling["id"]), ARCHIVE).await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let blocked = client.request(archive(&first["id"]), ARCHIVE).await;
    assert!(blocked["archivedAt"].is_null(), "{blocked}");
    assert_eq!(blocked["warnings"], expected);
    assert_eq!(blocked["error"], expected[0]["message"]);
    assert!(path.join("notes").exists());

    let mut remove = json!({"type":"project.remove.request","projectId":first["projectId"]});
    let blocked = client
        .request(remove.clone(), "project.remove.response")
        .await;
    assert_eq!(blocked["accepted"], false, "{blocked}");
    assert_eq!(blocked["removedWorkspaceIds"], json!([]));
    assert_eq!(
        blocked["blocked"],
        json!([{"workspaceId":first["id"],"warnings":expected}])
    );
    remove["force"] = json!(true);
    let removed = client.request(remove, "project.remove.response").await;
    assert_eq!(removed["accepted"], true, "{removed}");
    assert_eq!(removed["removedWorkspaceIds"].as_array().unwrap().len(), 2);
    assert!(!path.exists());
    assert!(!Path::new(clean["workspaceDirectory"].as_str().unwrap()).exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_warnings_name_the_plugin_and_a_broken_check_warns() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"version":1,"pluginsEnabled":true}"#,
    )
    .unwrap();
    let plugin = home.path().join("cloud");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"cloud","name":"Cloud","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    fs::write(
        plugin.join("index.server.ts"),
        r#"export default function contribute(server) {
            server.addHook("workspace.archive.before", ({ workspace }) => {
                if (workspace.cwd.endsWith("broken")) throw new Error("offline");
                return { warnings: [{ message: "A server is still running" }] };
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let daemon = start(home.path()).await;
    // This client does not know warnings, but a plugin still stops it.
    let (mut client, _) = Client::connect_with_options(&daemon, None, true).await;
    let reply = client
        .request(
            json!({"type":"plugin.directory.install.request","path":plugin}),
            "plugin.directory.install.response",
        )
        .await;
    assert_eq!(reply["plugin"]["status"], "running", "{reply}");
    let dir = tempfile::tempdir().unwrap();
    for (name, code, message, summary) in [
        (
            "fine",
            Value::Null,
            "A server is still running",
            "Cloud: A server is still running",
        ),
        (
            "broken",
            json!("check_failed"),
            "Couldn't check this workspace: offline",
            "Cloud: Couldn't check this workspace: offline",
        ),
    ] {
        let path = dir.path().join(name);
        fs::create_dir(&path).unwrap();
        let workspace = worktree(&mut client, json!({"kind":"directory","path":path})).await;
        let mut archive = json!({
            "type":"archive_workspace_request","workspaceId":workspace["id"]
        });
        let blocked = client.request(archive.clone(), ARCHIVE).await;
        assert_eq!(blocked["error"], summary, "{blocked}");
        let warning = &blocked["warnings"][0];
        assert_eq!(warning["code"], code);
        assert_eq!(warning["message"], message);
        assert_eq!(warning["plugin"], json!({"id":"cloud","name":"Cloud"}));
        archive["force"] = json!(true);
        let archived = client.request(archive, ARCHIVE).await;
        assert!(archived["archivedAt"].is_string(), "{archived}");
    }
    daemon.shutdown().await.unwrap();
}
