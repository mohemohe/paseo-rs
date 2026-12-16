use std::{fs, path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use serde_json::{Value, json};

use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

struct Offline;

impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude usage request")
    }
}

async fn start(home: &Path) -> DaemonHandle {
    start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.into(),
            listen: "0".into(),
        },
        DaemonIntegrations {
            network_interfaces: std::sync::Arc::new(paseo_daemon::integrations::OfflineNetworkInterfaces::default()),
            tunnels: Vec::new(),
            gh_program: home.join("fake-gh"),
            ssh_program: "/nonexistent/paseo-tests/ssh".into(),
            glab_program: "/nonexistent/paseo-tests/glab".into(),
            git_poll_interval: Duration::from_secs(60),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            claude_usage: Arc::new(Offline),
        },
    )
    .await
    .unwrap()
}

struct Client {
    socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    events: Vec<Value>,
}

impl Client {
    async fn connect(daemon: &DaemonHandle, capabilities: Value) -> Self {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        let mut client = Self {
            socket,
            events: Vec::new(),
        };
        let hello = json!({"type":"hello","protocolVersion":1,"clientType":"cli","clientId":uuid::Uuid::new_v4().to_string(),
            "capabilities":capabilities});
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        assert_eq!(info["payload"]["status"], "server_info");
        let features = &info["payload"]["features"];
        for feature in [
            "projectAdd",
            "stableProjectIdentity",
            "projectSuggestions",
            "projectCreateDirectory",
            "workspaceGithubRepositorySearch",
            "projectGithubClone",
        ] {
            assert_eq!(features[feature], true, "{feature}");
        }
        client
    }

    async fn next(&mut self) -> Value {
        timeout(Duration::from_secs(15), async {
            loop {
                if let Message::Text(text) = self.socket.next().await.unwrap().unwrap() {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    return frame["message"].clone();
                }
            }
        })
        .await
        .expect("session frame")
    }

    async fn request(&mut self, mut message: Value, response: &str) -> Value {
        // Workspace creation receipts use the request ID across connections.
        let id = uuid::Uuid::new_v4().to_string();
        message["requestId"] = json!(id);
        self.socket
            .send(Message::text(
                json!({"type":"session","message":message}).to_string(),
            ))
            .await
            .unwrap();
        loop {
            let next = self.next().await;
            if next["payload"]["requestId"] == id {
                assert_eq!(next["type"], response, "{next}");
                return next["payload"].clone();
            }
            self.events.push(next);
        }
    }

    async fn call(&mut self, message: Value) -> Value {
        let response = message["type"]
            .as_str()
            .unwrap()
            .replace("request", "response");
        self.request(message, &response).await
    }
    async fn listing(&mut self) -> Value {
        self.call(json!({"type":"fetch_workspaces_request"})).await
    }
}

#[tokio::test]
async fn register_empty_then_open_twice() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({"project_updates":true})).await;
    let add = json!({"type":"project.add.request","cwd":root.path()});
    let project = client.call(add.clone()).await["project"].clone();
    let id = &project["projectId"];
    assert!(id.is_string(), "{project}");
    assert!(
        client
            .events
            .iter()
            .any(|e| e["type"] == "project.update" && e["payload"]["project"]["projectId"] == *id)
    );
    assert_eq!(client.call(add).await["project"]["projectId"], *id);
    let listing = client.listing().await;
    assert_eq!(listing["entries"], json!([]));
    assert_eq!(listing["emptyProjects"].as_array().unwrap().len(), 1);
    assert_eq!(listing["emptyProjects"][0]["projectId"], *id);
    for kind in ["project.add.request", "open_project_request"] {
        let error = client
            .call(json!({"type":kind,"cwd":root.path().join("missing")}))
            .await;
        assert_eq!(error["errorCode"], "directory_not_found");
    }
    let open = json!({"type":"open_project_request","cwd":root.path()});
    let first = client.call(open.clone()).await;
    assert_eq!(first["workspace"]["projectId"], *id, "{first}");
    assert!(first["workspace"]["id"].is_string());
    assert_eq!(
        client.call(open).await["workspace"]["id"],
        first["workspace"]["id"]
    );
    assert_eq!(
        client.listing().await["entries"].as_array().unwrap().len(),
        1
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn opening_retained_directory_reuses_archived_workspace() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let open = json!({"type":"open_project_request","cwd":root.path()});
    let first = client.call(open.clone()).await;
    let id = &first["workspace"]["id"];
    assert!(id.is_string(), "{first}");
    let archived = client
        .call(json!({"type":"archive_workspace_request","workspaceId":id}))
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    assert_eq!(client.listing().await["entries"], json!([]));
    let reopened = client.call(open).await;
    assert_eq!(reopened["workspace"]["id"], *id, "{reopened}");
    assert_eq!(
        client.listing().await["entries"].as_array().unwrap().len(),
        1
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopening_archived_directory_restores_workspace_agents() {
    use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};

    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let open = json!({"type":"open_project_request","cwd":root.path()});
    let first = client.call(open.clone()).await;
    let id = &first["workspace"]["id"];
    daemon.shutdown().await.unwrap();

    let mut agent = StoredAgentRecord::minimal(
        "history",
        "claude",
        first["workspace"]["workspaceDirectory"].as_str().unwrap(),
        "2026-01-01T00:00:00.000Z",
    );
    agent.workspace_id = Some(id.as_str().unwrap().to_owned());
    AgentStorage::new(home.path().join("agents"))
        .upsert(agent)
        .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let archived = client
        .call(json!({"type":"archive_workspace_request","workspaceId":id}))
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let history = client
        .call(json!({"type":"fetch_agent_history_request"}))
        .await;
    assert_eq!(history["entries"][0]["agent"]["id"], "history", "{history}");
    client
        .call(json!({"type":"fetch_workspaces_request","subscribe":{}}))
        .await;
    client.events.clear();
    let reopened = client.call(open).await;
    assert_eq!(reopened["workspace"]["id"], *id, "{reopened}");
    let agents = client
        .call(json!({"type":"fetch_agents_request","scope":"active"}))
        .await;
    assert_eq!(agents["entries"][0]["agent"]["id"], "history", "{agents}");
    assert_eq!(
        client
            .events
            .iter()
            .filter(|event| event["type"] == "workspace_update"
                && event["payload"]["workspace"]["id"] == *id)
            .count(),
        1
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn directory_creation_validates_and_registers() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let create = |name: &str| json!({"type":"project.create_directory.request","parentPath":root.path(),"name":name});
    for name in ["..", "a/b", "a\\b", "C:foo", " trailing "] {
        assert_eq!(client.call(create(name)).await["errorCode"], "invalid_name");
    }
    let mut missing = create("child");
    missing["parentPath"] = json!(root.path().join("missing"));
    assert_eq!(
        client.call(missing).await["errorCode"],
        "parent_directory_not_found"
    );
    let made = client.call(create("child")).await;
    assert!(root.path().join("child").is_dir());
    assert_eq!(made["directoryPath"], json!(root.path().join("child")));
    assert!(made["project"]["projectId"].is_string());
    assert_eq!(
        client.call(create("child")).await["errorCode"],
        "directory_exists"
    );
    assert_eq!(
        client.listing().await["emptyProjects"][0]["projectId"],
        made["project"]["projectId"]
    );
    daemon.shutdown().await.unwrap();
}

fn configure_history(home: &Path) {
    fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":{"claude":{
            "env":{"CLAUDE_CONFIG_DIR":home.join("claude")}
        }}}})
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn suggestions_include_external_history_and_merge_imported_sessions() {
    use paseo_core::agent_storage::{AgentPersistenceHandle, AgentStorage, StoredAgentRecord};
    let home = tempfile::tempdir().unwrap();
    configure_history(home.path());
    let cwd = home.path().canonicalize().unwrap().join("external");
    fs::create_dir(&cwd).unwrap();
    let dir = paseo_agent::claude_project_dir(&home.path().join("claude"), &cwd);
    fs::create_dir_all(&dir).unwrap();
    for (id, prompt, offset) in [
        ("old", "Old", -1),
        ("first", "First", 0),
        ("second", "Second", 60),
        (
            "metadata",
            "  Generate metadata for a coding agent based on the user prompt. Test",
            120,
        ),
        (
            "title",
            "  Generate a title and a git branch name for a coding agent test",
            180,
        ),
    ] {
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(
            &path,
            json!({"type":"user","sessionId":id,"cwd":cwd,
            "message":{"role":"user","content":prompt}})
            .to_string(),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH + Duration::from_secs((1_735_689_600_i64 + offset) as u64),
            )
            .unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let request = json!({"type":"project.suggestions.request","since":"2025-01-01T00:00:00.000Z","providers":["claude"]});
    let result = client.call(request.clone()).await;
    assert_eq!(result["providerErrors"], json!([]));
    assert_eq!(
        result["suggestions"],
        json!([{"rootPath":cwd,"displayName":"external",
        "sessionCount":2,"providerIds":["claude"],"lastActivityAt":"2025-01-01T00:01:00.000Z"}])
    );

    // AgentStorage loads its on-disk records once per daemon.
    drop(client);
    daemon.shutdown().await.unwrap();
    let mut agent = StoredAgentRecord::minimal(
        "imported",
        "claude",
        cwd.to_string_lossy(),
        "2025-01-01T00:05:00.000Z",
    );
    agent.persistence = AgentPersistenceHandle::new("claude", "second").into();
    AgentStorage::new(home.path().join("agents"))
        .upsert(agent)
        .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let merged = client.call(request).await;
    assert_eq!(merged["suggestions"][0]["sessionCount"], 2, "{merged}");
    assert_eq!(
        merged["suggestions"][0]["lastActivityAt"],
        "2025-01-01T00:05:00.000Z"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn suggestions_group_and_exclude_added_projects() {
    use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
    let home = tempfile::tempdir().unwrap();
    configure_history(home.path());
    let root = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(home.path().join("agents"));
    for (id, provider, time) in [
        ("one", "codex", "2025-01-02T00:00:00.000Z"),
        ("two", "claude", "2025-01-03T00:00:00.000Z"),
        ("old", "claude", "2020-01-01T00:00:00.000Z"),
    ] {
        storage
            .upsert(StoredAgentRecord::minimal(
                id,
                provider,
                root.path().to_string_lossy(),
                time,
            ))
            .unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let list = json!({"type":"project.suggestions.request","since":"2025-01-01T00:00:00.000Z"});
    let result = client.call(list.clone()).await;
    assert_eq!(result["providerErrors"], json!([]));
    assert_eq!(result["suggestions"][0]["sessionCount"], 2, "{result}");
    assert_eq!(
        result["suggestions"][0]["providerIds"],
        json!(["claude", "codex"])
    );
    assert_eq!(
        result["suggestions"][0]["lastActivityAt"],
        "2025-01-03T00:00:00.000Z"
    );
    #[cfg(unix)]
    {
        let config = home.path().join("claude");
        fs::create_dir_all(&config).unwrap();
        let projects = config.join("projects");
        std::os::unix::fs::symlink(&projects, &projects).unwrap();
        let partial = client.call(list.clone()).await;
        assert_eq!(partial["suggestions"], result["suggestions"]);
        assert_eq!(partial["providerErrors"][0]["provider"], "claude");
        assert!(partial["providerErrors"][0]["message"].is_string());
    }
    let mut filtered = list.clone();
    filtered["providers"] = json!(["codex"]);
    let filtered = client.call(filtered).await;
    assert_eq!(filtered["providerErrors"], json!([]));
    assert_eq!(filtered["suggestions"][0]["sessionCount"], 1);
    client
        .call(json!({"type":"project.add.request","cwd":root.path()}))
        .await;
    assert_eq!(client.call(list).await["suggestions"], json!([]));
    daemon.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn github_offline_search_and_clone() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let search = json!({"type":"workspace.github.search_repositories.request","query":"sample"});
    let missing = client.call(search.clone()).await;
    assert_eq!(missing["status"], "unavailable");
    assert_eq!(missing["reason"], "gh_missing");
    let gh = home.path().join("fake-gh");
    std::fs::write(&gh,r#"#!/bin/sh
case "$1 $2" in
"config get") echo ssh ;;
"search repos")
  case "$3" in
    denied) exit 4 ;;
    failed) echo "search failed" >&2; exit 1 ;;
  esac
  echo '[{"id":42,"name":"sample","fullName":"owner/sample","isPrivate":true,"updatedAt":"2025-01-01T00:00:00Z","url":"https://github.com/owner/sample"}]' ;;
"repo clone") test "$3" = "git@github.com:owner/sample.git" && mkdir "$4" && touch "$4/README" ;;
*) exit 2 ;;
esac
"#).unwrap();
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (query, status) in [("denied", "unauthenticated"), ("failed", "error")] {
        let mut request = search.clone();
        request["query"] = json!(query);
        assert_eq!(client.call(request).await["status"], status);
    }
    let result = client.call(search).await;
    assert_eq!(result["status"], "success", "{result}");
    assert_eq!(result["repositories"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["repositories"][0]["cloneUrl"],
        "git@github.com:owner/sample.git"
    );
    let cloned=client.call(json!({"type":"project.github.clone.request","repo":"owner/sample","cloneProtocol":"ssh","targetDirectory":root.path()})).await;
    assert!(cloned["error"].is_null(), "{cloned}");
    assert!(root.path().join("sample/README").is_file());
    assert_eq!(cloned["checkoutPath"], json!(root.path().join("sample")));
    assert!(cloned["project"]["projectId"].is_string());
    assert_eq!(
        client.listing().await["emptyProjects"][0]["projectId"],
        cloned["project"]["projectId"]
    );
    daemon.shutdown().await.unwrap();
}
