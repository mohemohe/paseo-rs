use std::{path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
use paseo_core::storage_json::OptionalNullable;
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
            plugin_registry: None,
            network_interfaces: std::sync::Arc::new(
                paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
            ),
            tunnels: Vec::new(),
            gh_program: home.join("nonexistent-gh"),
            ssh_program: "/nonexistent/paseo-tests/ssh".into(),
            tea_program: "/nonexistent/paseo-tests/tea".into(),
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
    async fn connect(daemon: &DaemonHandle) -> Self {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        let mut client = Self {
            socket,
            events: Vec::new(),
        };
        let hello = json!({"type":"hello","protocolVersion":1,"clientType":"cli","clientId":"manage",
            "capabilities":{"owned_subscriptions":true}});
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        assert_eq!(info["payload"]["status"], "server_info");
        let features = &info["payload"]["features"];
        assert_eq!(features["backgroundWorkspaces"], true);
        assert_eq!(features["backgroundAgents"], true);
        assert_eq!(features["toolPolicyEvaluation"], true);
        assert_eq!(features["entityMetadata"], true);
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

    async fn event(&mut self, name: &str) -> Value {
        loop {
            if let Some(i) = self.events.iter().position(|event| event["type"] == name) {
                return self.events.remove(i)["payload"].clone();
            }
            let next = self.next().await;
            self.events.push(next);
        }
    }

    async fn create(&mut self, source: Value) -> Value {
        let payload = self
            .request(
                json!({"type":"workspace.create.request","source":source}),
                "workspace.create.response",
            )
            .await;
        assert!(payload["error"].is_null(), "{payload}");
        self.events.clear(); // discard the causal, unframed creation upsert
        payload["workspace"].clone()
    }

    async fn directory(&mut self, path: &Path) -> Value {
        self.create(json!({"kind":"directory","path":path})).await["id"].clone()
    }

    async fn subscribe(&mut self) -> Value {
        self.request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await
    }

    async fn fetch(&mut self, id: &str) -> Value {
        self.request(
            json!({"type":"fetch_workspace_request","workspaceId":id}),
            "fetch_workspace_response",
        )
        .await
    }
    async fn patch(&mut self, id: &Value, patch: Value) -> Value {
        self.request(
            json!({"type":"workspace.metadata.update.request","workspaceId":id,"patch":patch}),
            "workspace.metadata.update.response",
        )
        .await
    }
}

#[tokio::test]
async fn fetch_and_patch_workspace() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon).await;
    let id = client.directory(dir.path()).await;
    let listing = client.subscribe().await;
    let key = id.as_str().unwrap();
    let found = client.fetch(&format!(" {key} ")).await;
    assert_eq!(found["workspace"], listing["entries"][0]);
    assert_eq!(found["error"], Value::Null);
    let missing = client.fetch("missing").await;
    assert_eq!(missing["workspace"], Value::Null);
    assert_eq!(missing["error"], Value::Null);
    let empty = client.fetch("  ").await;
    assert_eq!(empty["workspace"], Value::Null);
    assert_eq!(empty["error"], "workspaceId is required");
    let rejected = client.patch(&json!("missing"), json!({})).await;
    assert_eq!(rejected["accepted"], false);
    assert_eq!(rejected["error"], "Workspace not found");
    let mut updated_at = found["workspace"]["updatedAt"].clone();
    let initial = json!({"a":{"old":1},"b":2,"keep":true});
    for (patch, expected) in [
        (initial.clone(), initial),
        (
            json!({"a":{"new":3},"b":null}),
            json!({"a":{"new":3},"keep":true}),
        ),
    ] {
        // The wire timestamp has millisecond precision.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let reply = client.patch(&id, patch).await;
        assert_eq!(reply["accepted"], true);
        assert_eq!(reply["metadata"], expected);
        assert!(
            !client
                .events
                .iter()
                .any(|e| e["type"] == "workspace_update")
        );
        let update = client.event("workspace_update").await;
        assert_eq!(update["subscriptionId"], listing["subscriptionId"]);
        assert_eq!(update["workspace"]["metadata"], expected);
        let next = &update["workspace"]["updatedAt"];
        assert!(next.as_str().unwrap() > updated_at.as_str().unwrap());
        updated_at = next.clone();
        assert_eq!(client.fetch(key).await["workspace"]["metadata"], expected);
    }
    daemon.shutdown().await.unwrap();
}

const STAMP: &str = "2026-01-01T00:00:00.000Z";

fn seed(home: &Path, archived: bool) {
    use paseo_core::registry::{
        ProjectKind, ProjectRegistry, RegistryPaths, WorkspaceKind, WorkspaceRegistry,
        create_project_record, create_workspace_record,
    };
    let paths = RegistryPaths::new(home);
    let cwd = home.to_str().unwrap();
    let mut project = create_project_record(cwd.into(), ProjectKind::NonGit, STAMP.into());
    if archived {
        project.archived_at = Some(STAMP.to_owned()).into();
    }
    let registry = WorkspaceRegistry::new(paths.workspaces_file);
    for id in ["one", "two", "three", "hidden"] {
        let mut w = create_workspace_record(
            project.project_id.clone(),
            cwd.into(),
            WorkspaceKind::Directory,
            id.into(),
            STAMP.into(),
        );
        w.workspace_id = id.into();
        w.title = Some("Orchid".into());
        w.labels = Some(vec!["urgent".into()]);
        w.branch = Some(
            if id == "three" {
                "main"
            } else {
                "feature/peacock"
            }
            .into(),
        );
        w.background = id == "hidden";
        registry.upsert(w).unwrap();
    }
    ProjectRegistry::new(paths.projects_file)
        .upsert(project)
        .unwrap();
}

#[tokio::test]
async fn archived_project_hides_active_workspace() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), true);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon).await;
    assert_eq!(client.subscribe().await["entries"], json!([]));
    let reply = client.fetch("one").await;
    assert_eq!(reply.get("workspace"), Some(&Value::Null));
    assert_eq!(reply.get("error"), Some(&Value::Null));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn search_across_title_label_branch_counts_before_paging() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), false);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon).await;
    let mut request = json!({"type":"fetch_workspaces_request","filter":{"query":"orchid urgent peacock"},"page":{"limit":1}});
    let first = client
        .request(request.clone(), "fetch_workspaces_response")
        .await;
    assert_eq!(first["pageInfo"]["totalCount"], 2, "{first}");
    assert_eq!(first["entries"].as_array().unwrap().len(), 1);
    request["page"]["cursor"] = first["pageInfo"]["nextCursor"].clone();
    let second = client.request(request, "fetch_workspaces_response").await;
    assert_eq!(second["pageInfo"]["totalCount"], 2);
    assert_ne!(first["entries"][0]["id"], second["entries"][0]["id"]);
    let empty = client
        .request(
            json!({"type":"fetch_workspaces_request","filter":{"query":"absentword"}}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(empty["pageInfo"]["totalCount"], 0);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn caller_workspace_and_background_precedence() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), false);
    let storage = AgentStorage::new(home.path().join("agents"));
    for (id, parent) in [("worker", "hidden"), ("bg", "one"), ("old", "one")] {
        let mut agent =
            StoredAgentRecord::minimal(id, "claude", home.path().to_str().unwrap(), STAMP);
        agent.workspace_id = Some(parent.into());
        agent.background = Some(id == "bg");
        if id == "old" {
            agent.archived_at = OptionalNullable::Value(STAMP.into());
        }
        storage.upsert(agent).unwrap();
    }
    storage.flush().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon).await;
    for (caller, parent, explicit) in [
        ("worker", "hidden", false),
        ("bg", "one", false),
        ("worker", "hidden", true),
        ("old", "", false),
        ("unknown", "", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut request = json!({"type":"workspace.create.request","callerAgentId":caller,"source":{"kind":"directory","path":dir.path()}});
        if explicit {
            request["background"] = json!(false);
        }
        request["idempotencyKey"] = json!(uuid::Uuid::new_v4().to_string());
        let reply = client
            .request(request.clone(), "workspace.create.response")
            .await;
        if parent.is_empty() {
            assert_eq!(reply["creation"]["phase"], "failed");
            let retry = client.request(request, "workspace.create.response").await;
            assert_eq!(retry["creation"], reply["creation"]);
            assert_eq!(retry["error"], reply["error"]);
            assert_eq!(retry["workspace"], Value::Null);
            assert_eq!(reply["error"], format!("Caller agent {caller} not found"));
            assert_eq!(reply["workspace"], Value::Null);
        } else {
            let workspace = &reply["workspace"];
            assert_eq!(workspace["parentWorkspaceId"], parent, "{reply}");
            assert_eq!(workspace["background"], !explicit);
            let stored = client.fetch(workspace["id"].as_str().unwrap()).await;
            assert_eq!(stored["workspace"]["parentWorkspaceId"], parent);
        }
    }
    daemon.shutdown().await.unwrap();
}
