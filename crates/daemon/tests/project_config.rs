#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use workspace_rpc::{Client, start};

async fn read(client: &mut Client, root: &Path) -> Value {
    client
        .request(
            json!({"type":"read_project_config_request","repoRoot":root}),
            "read_project_config_response",
        )
        .await
}

async fn write(client: &mut Client, root: &Path, config: &Value, revision: &Value) -> Value {
    client
        .request(
            json!({"type":"write_project_config_request","repoRoot":root,
        "config":config,"expectedRevision":revision}),
            "write_project_config_response",
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_edits_require_a_known_root_and_matching_revision() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(
        read(&mut client, &root).await["error"]["code"],
        "project_not_found"
    );
    let created = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":root}}),
            "workspace.create.response",
        )
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    let missing = read(&mut client, &root).await;
    assert_eq!(missing["ok"], true, "{missing}");
    assert_eq!(missing.get("config"), Some(&Value::Null));
    assert_eq!(missing.get("revision"), Some(&Value::Null));

    let config = json!({"future":{"enabled":true},"worktree":{"setup":"echo hi","unknown":42},
        "scripts":{"dev":{"command":"run","extension":true}}});
    let first = write(&mut client, &root, &config, &Value::Null).await;
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["hasUncommittedWorktreeSetupChanges"], true, "{first}");
    let saved = read(&mut client, &root).await;
    assert_eq!(saved["config"], config);
    assert_eq!(saved["revision"], first["revision"]);
    let revision = &saved["revision"];
    for stale in [
        Value::Null,
        json!({"size":0,"mtimeMs":revision["mtimeMs"]}),
        json!({"size":revision["size"],"mtimeMs":0}),
    ] {
        let rejected = write(&mut client, &root, &json!({}), &stale).await;
        assert_eq!(
            rejected["error"],
            json!({"code":"stale_project_config","currentRevision":revision})
        );
    }
    let mut update = saved["config"].clone();
    update["worktree"]["setup"] = json!([]);
    let edited = write(&mut client, &root, &update, revision).await;
    assert_eq!(edited["ok"], true, "{edited}");
    assert_eq!(edited["hasUncommittedWorktreeSetupChanges"], false);
    assert_ne!(edited["revision"], *revision);
    let path = root.join("paseo.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        update
    );
    let invalid = write(
        &mut client,
        &root,
        &json!({"scripts":{"dev":false}}),
        &edited["revision"],
    )
    .await;
    assert_eq!(invalid["error"]["code"], "invalid_project_config");
    for content in ["{", r#"{"worktree":{"setup":[42]}}"#] {
        fs::write(&path, content).unwrap();
        assert_eq!(
            read(&mut client, &root).await["error"]["code"],
            "invalid_project_config"
        );
    }
    daemon.shutdown().await.unwrap();
}
