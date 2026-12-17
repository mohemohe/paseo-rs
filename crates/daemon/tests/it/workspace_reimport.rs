use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use paseo_agent::claude_project_dir;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn failed_workspace_reimport_can_retry() {
    recover(false).await;
}

#[tokio::test]
async fn empty_workspace_archive_preserves_individually_archived_agent() {
    recover(true).await;
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap().join("project");
    fs::create_dir(&cwd).unwrap();
    let root = home.path().join("claude");
    let command = fake_claude::find().expect("fake Claude");
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{
            "command":[command],"env":{"CLAUDE_CONFIG_DIR":root}
        }}}})
        .to_string(),
    )
    .unwrap();
    let dir = claude_project_dir(&root, &cwd);
    fs::create_dir_all(&dir).unwrap();
    for handle in ["original", "fresh"] {
        let row = json!({"type":"user","sessionId":handle,"cwd":cwd,"uuid":"first",
            "message":{"role":"user","content":"Hello"}});
        fs::write(dir.join(format!("{handle}.jsonl")), format!("{row}\n")).unwrap();
    }
    (home, cwd, dir)
}

async fn recover(independent: bool) {
    let (home, cwd, dir) = setup();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let import = |handle: &str| {
        json!({"type":"import_agent_request","providerId":"claude",
        "providerHandleId":handle,"cwd":cwd})
    };
    let first = client.request(import("original"), "status").await;
    let id = &first["agentId"];
    assert!(id.is_string(), "{first}");
    if independent {
        client
            .request(
                json!({"type":"archive_agent_request","agentId":id}),
                "agent_archived",
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let archived = client
        .request(
            json!({"type":"archive_workspace_request",
        "workspaceId":first["agent"]["workspaceId"]}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    if independent {
        let fresh = client.request(import("fresh"), "status").await;
        assert_eq!(
            fresh["agent"]["workspaceId"], first["agent"]["workspaceId"],
            "{fresh}"
        );
    } else {
        let path = dir.join("original.jsonl");
        let saved = dir.join("saved");
        fs::rename(&path, &saved).unwrap();
        fs::create_dir(&path).unwrap();
        let failed = client.request(import("original"), "status").await;
        assert_eq!(failed["status"], "agent_create_failed", "{failed}");
        fs::remove_dir(&path).unwrap();
        fs::rename(saved, path).unwrap();
    }
    let history = client
        .request(
            json!({"type":"fetch_agent_history_request","filter":{"archivedOnly":true}}),
            "fetch_agent_history_response",
        )
        .await;
    assert_eq!(history["entries"][0]["agent"]["id"], *id, "{history}");
    let retry = client.request(import("original"), "status").await;
    assert_eq!(retry["agentId"], *id, "{retry}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unmarked_reimport_preserves_individually_archived_agent() {
    use paseo_core::{
        agent_storage::{AgentStorage, StoredAgentRecord},
        registry::{RegistryPaths, WorkspaceRegistry},
    };

    let (home, cwd, _) = setup();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let import = json!({"type":"import_agent_request","providerId":"claude",
        "providerHandleId":"original","cwd":cwd});
    let first = client.request(import.clone(), "status").await;
    let id = first["agentId"].as_str().unwrap();
    let workspace = first["agent"]["workspaceId"].as_str().unwrap();
    daemon.shutdown().await.unwrap();

    let exact = "2026-01-01T00:01:00.000Z";
    let earlier = "2026-01-01T00:00:30.000Z";
    WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file)
        .update_with(workspace, |w| {
            w.archived_at = Some(exact.to_owned()).into();
            w.metadata.remove("paseo.workspaceArchiveStamp");
        })
        .unwrap()
        .unwrap();
    let storage = AgentStorage::new(home.path().join("agents"));
    storage
        .update_with(id, |a| a.archived_at = exact.to_owned().into())
        .unwrap()
        .unwrap();
    let mut other = StoredAgentRecord::minimal("other", "claude", cwd.to_str().unwrap(), earlier);
    other.workspace_id = Some(workspace.to_owned());
    other.archived_at = earlier.to_owned().into();
    storage.upsert(other).unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let retry = client.request(import, "status").await;
    assert_eq!(retry["agentId"], id, "{retry}");
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    let imported = storage.get(id).unwrap().unwrap();
    assert!(imported.archived_at.as_option().is_none());
    let other = storage.get("other").unwrap().unwrap();
    assert_eq!(other.archived_at.into_option().as_deref(), Some(earlier));
}
