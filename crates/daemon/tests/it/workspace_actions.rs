//! Workspace action wire and persistence tests with disposable homes and local Git only.

use crate::fake_claude;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use paseo_core::agent_storage::{
    AgentStatus, AgentStorage, AttentionReason, StoredAgentRecord, project_dir_name_from_cwd,
};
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
    async fn connect(daemon: &DaemonHandle, permissions: Option<Value>) -> Self {
        Self::connect_as(daemon, permissions, true).await
    }

    async fn connect_as(daemon: &DaemonHandle, permissions: Option<Value>, owned: bool) -> Self {
        Self::connect_with_capabilities(daemon, permissions, json!({"owned_subscriptions": owned}))
            .await
    }

    async fn connect_with_capabilities(
        daemon: &DaemonHandle,
        permissions: Option<Value>,
        capabilities: Value,
    ) -> Self {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        let mut client = Self {
            socket,
            events: Vec::new(),
        };
        let mut hello = json!({
            "type":"hello","protocolVersion":1,"clientType":"cli","clientId":"actions",
            "capabilities":capabilities
        });
        if let Some(permissions) = permissions {
            hello["sessionPermissions"] = permissions;
        }
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        assert_eq!(info["payload"]["status"], "server_info");
        for key in [
            "workspacePinning",
            "workspaceArchiveUndo",
            "workspaceLabels",
            "workspaceMarkUnread",
        ] {
            assert_eq!(info["payload"]["features"][key], true, "{key}");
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

    async fn checkout_status(&mut self, path: &Path) -> Value {
        self.request(
            json!({"type":"checkout_status_request","cwd":path}),
            "checkout_status_response",
        )
        .await
    }

    async fn archive(&mut self, id: &Value, force: bool) -> Value {
        let mut msg = json!({"type":"archive_workspace_request","workspaceId":id});
        if force {
            msg["force"] = json!(true);
        }
        self.request(msg, "archive_workspace_response").await
    }

    async fn undo(&mut self, id: &Value) -> Value {
        self.request(
            json!({"type":"workspace.archive.undo.request","workspaceId":id}),
            "workspace.archive.undo.response",
        )
        .await
    }

    async fn mark(&mut self, id: &Value) -> Value {
        self.request(
            json!({"type":"workspace.mark_unread.request","workspaceId":id}),
            "workspace.mark_unread.response",
        )
        .await
    }

    async fn clear(&mut self, ids: &Value) -> Value {
        self.request(
            json!({"type":"workspace.clear_attention.request","workspaceId":ids}),
            "workspace.clear_attention.response",
        )
        .await
    }
}

fn read(path: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn registry(home: &Path) -> Value {
    read(home.join("projects/workspaces.v2.json"))
}

#[tokio::test]
async fn title_reset_permissions_and_archive_empty_project() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    let listing = client.subscribe().await;
    let sub = &listing["subscriptionId"];
    let original = &listing["entries"][0];
    let rename = |id: &Value, title: Value| json!({"type":"workspace.title.set.request","workspaceId":id,"title":title});
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    for denied in [
        rename(&id, json!("denied")),
        json!({"type":"workspace.mark_unread.request","workspaceId":id}),
        json!({"type":"archive_workspace_request","workspaceId":id}),
        assignment(&id, "denied", "red", true),
    ] {
        assert_eq!(
            reader.request(denied, "rpc_error").await["code"],
            "access_denied"
        );
    }
    for (input, expected) in [
        (json!("  One  two "), json!("One  two")),
        (json!("   "), Value::Null),
        (json!("renamed"), json!("renamed")),
        (Value::Null, Value::Null),
    ] {
        let reply = client
            .request(rename(&id, input), "workspace.title.set.response")
            .await;
        assert_eq!(reply["accepted"], true);
        assert_eq!(reply["title"], expected);
        assert!(reply["error"].is_null());
        assert!(
            !client
                .events
                .iter()
                .any(|event| event["type"] == "workspace_update"
                    && event["payload"]["subscriptionId"] == *sub)
        );
        let update = client.event("workspace_update").await;
        assert_eq!(update["subscriptionId"], *sub);
        assert_eq!(update["workspace"]["title"], expected);
        assert_eq!(
            update["workspace"]["name"],
            if expected.is_null() {
                &original["name"]
            } else {
                &expected
            }
            .clone()
        );
        let stored = &registry(home.path())[0];
        assert_eq!(stored.get("title"), Some(&expected));
        assert_eq!(stored["displayName"], original["name"]);
        assert_eq!(stored["updatedAt"], update["workspace"]["updatedAt"]);
    }
    let missing = json!("missing");
    let reply = client
        .request(
            rename(&missing, json!("no")),
            "workspace.title.set.response",
        )
        .await;
    assert_eq!(reply["accepted"], false);
    assert_eq!(reply["error"], "Workspace not found");
    assert_eq!(client.mark(&id).await["success"], false);
    assert_eq!(
        client.archive(&missing, false).await["error"],
        "Workspace not found: missing"
    );
    assert_eq!(client.undo(&missing).await["accepted"], false);
    let archived = client.archive(&id, true).await;
    assert_eq!(archived["removedDirectory"], false);
    assert!(archived["archivedAt"].is_string());
    assert!(dir.path().is_dir());
    assert_eq!(
        registry(home.path())[0]["archivedAt"],
        archived["archivedAt"]
    );
    let progress = client.event("workspace_update").await;
    assert_eq!(progress["workspace"]["archivingAt"], archived["archivedAt"]);
    let removed = client.event("workspace_update").await;
    assert_eq!(removed["kind"], "remove");
    assert_eq!(removed["id"], id);
    assert_eq!(removed["emptyProject"]["projectId"], original["projectId"]);
    assert!(removed.get("removedProjectId").is_none());
    assert_eq!(client.mark(&id).await["success"], false);
    assert_eq!(client.clear(&id).await["success"], false);
    assert_eq!(client.undo(&id).await["accepted"], true);
    let restored = client.event("workspace_update").await;
    assert_eq!(restored["workspace"]["id"], id);
    assert!(restored["workspace"]["archivingAt"].is_null());
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    daemon.shutdown().await.unwrap();
}

fn assignment(id: &Value, name: &str, color: &str, assigned: bool) -> Value {
    json!({"type":"workspace.label.assignment.set.request","workspaceId":id,
        "label":{"name":name,"color":color},"assigned":assigned})
}

#[tokio::test]
async fn label_assignments_catalog_events_and_cursor_recovery() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    let sub = client.subscribe().await["subscriptionId"].clone();
    let mut watcher = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let list = "workspace.label.list.response";
    let assign = "workspace.label.assignment.set.response";
    let rejected = watcher
        .request(
            json!({
                "type":"workspace.label.list.request","subscribe":{"subscriptionId":"chosen"}
            }),
            "rpc_error",
        )
        .await;
    assert_eq!(rejected["code"], "handler_error");
    assert_eq!(rejected["requestType"], "workspace.label.list.request");
    let initial = watcher
        .request(
            json!({"type":"workspace.label.list.request","subscribe":{}}),
            list,
        )
        .await;
    let mut legacy = Client::connect_as(&daemon, None, false).await;
    let snapshot = legacy
        .request(
            json!({"type":"workspace.label.list.request","subscribe":{}}),
            list,
        )
        .await;
    assert!(snapshot.get("subscriptionId").is_none());
    let generation = &initial["sync"]["generation"];
    uuid::Uuid::parse_str(generation.as_str().unwrap()).unwrap();
    assert_eq!(initial["labels"], json!([]));
    assert_eq!(
        initial["sync"],
        json!({"mode":"snapshot","generation":generation,"headSeq":0,"removals":[]})
    );
    let owned = &initial["subscriptionId"];
    assert!(owned.is_string());
    let label = json!({"name":"Release Notes","color":"violet"});
    let result = client
        .request(
            assignment(&id, "  Release  \tNotes ", "violet", true),
            assign,
        )
        .await;
    assert_eq!(result["label"], label);
    assert_eq!(result["workspaceLabels"], json!(["Release Notes"]));
    let event = watcher.event("workspace.label.update").await;
    let untagged = legacy.event("workspace.label.update").await;
    assert_eq!(untagged["label"], label);
    assert!(untagged.get("subscriptionId").is_none());
    assert_eq!(
        event,
        json!({"subscriptionId":owned,"kind":"upsert","generation":generation,"seq":1,"label":label})
    );
    let update = client.event("workspace_update").await;
    assert_eq!(update["subscriptionId"], sub);
    assert_eq!(update["workspace"]["labels"], result["workspaceLabels"]);
    let projects = home.path().join("projects");
    assert_eq!(
        registry(home.path())[0]["labels"],
        result["workspaceLabels"]
    );
    assert_eq!(read(projects.join("workspace-labels.json")), json!([label]));
    assert!(!projects.join("workspace-labels.transaction.json").exists());
    let removed = client
        .request(assignment(&id, "reLEASE notes", "red", false), assign)
        .await;
    assert_eq!(removed["label"], label);
    assert_eq!(removed["workspaceLabels"], json!([]));
    assert!(registry(home.path())[0].get("labels").is_none());
    assert!(
        client.event("workspace_update").await["workspace"]
            .get("labels")
            .is_none()
    );
    let sync = |seq| json!({"type":"workspace.label.list.request","sync":{"generation":generation,"afterSeq":seq}});
    for (seq, mode, labels) in [
        (0, "changes", json!([label])),
        (1, "changes", json!([])),
        (2, "snapshot", json!([label])),
    ] {
        let result = watcher.request(sync(seq), list).await;
        assert_eq!(result["sync"]["mode"], mode);
        assert_eq!(result["sync"]["headSeq"], 1);
        assert_eq!(result["labels"], labels);
    }
    watcher
        .request(
            json!({"type":"subscription.release.request","subscriptionId":owned}),
            "subscription.release.response",
        )
        .await;
    client
        .request(assignment(&id, "Next", "teal", true), assign)
        .await;
    assert_eq!(
        watcher.request(sync(1), list).await["labels"],
        json!([{"name":"Next","color":"teal"}])
    );
    assert!(watcher.events.is_empty());
    assert_eq!(
        client
            .request(assignment(&id, " ", "red", true), "rpc_error")
            .await["code"],
        "label_name_empty"
    );
    assert_eq!(
        client
            .request(assignment(&json!("missing"), "X", "red", true), "rpc_error")
            .await["code"],
        "workspace_not_found"
    );
    client.archive(&id, false).await;
    assert_eq!(
        client
            .request(assignment(&id, "X", "red", true), "rpc_error")
            .await["code"],
        "workspace_not_found"
    );
    daemon.shutdown().await.unwrap();
    let daemon = start(home.path()).await;
    let mut reconnected = Client::connect(&daemon, None).await;
    let result = reconnected.request(sync(1), list).await;
    assert_eq!(result["sync"]["mode"], "snapshot");
    assert_ne!(result["sync"]["generation"], *generation);
    assert_eq!(
        result["labels"],
        read(projects.join("workspace-labels.json"))
    );
    daemon.shutdown().await.unwrap();
}

fn seed_agent_directory(home: &Path) {
    use paseo_core::registry::{
        ProjectKind, ProjectRegistry, RegistryPaths, WorkspaceKind, WorkspaceRegistry,
        create_project_record, create_workspace_record,
    };
    use paseo_core::storage_json::RequiredNullable;

    let paths = RegistryPaths::new(home);
    let stamp = "2026-01-01T00:00:00.000Z";
    let cwd = home.to_str().unwrap();
    let project = create_project_record(cwd.into(), ProjectKind::NonGit, stamp.into());
    let workspaces = WorkspaceRegistry::new(paths.workspaces_file);
    for id in ["public", "hidden", "archived"] {
        let mut workspace = create_workspace_record(
            project.project_id.clone(),
            cwd.into(),
            WorkspaceKind::Directory,
            id.into(),
            stamp.into(),
        );
        workspace.workspace_id = id.into();
        workspace.background = id == "hidden";
        if id == "archived" {
            workspace.archived_at = RequiredNullable::value(stamp.into());
        }
        workspaces.upsert(workspace).unwrap();
    }
    ProjectRegistry::new(paths.projects_file)
        .upsert(project)
        .unwrap();
    let storage = AgentStorage::new(home.join("agents"));
    for (second, id, workspace) in [
        (0, "normal", "public"),
        (1, "worker", "hidden"),
        (2, "background", "hidden"),
        (3, "private", "public"),
        (4, "old", "archived"),
        (5, "retired", "public"),
    ] {
        let mut agent = StoredAgentRecord::minimal(
            id,
            "claude",
            cwd,
            format!("2026-01-01T00:00:0{second}.000Z"),
        );
        agent.workspace_id = Some(workspace.into());
        agent.internal = Some(id == "private");
        agent.background = Some(id == "background");
        if id == "retired" {
            agent.archived_at = OptionalNullable::Value(stamp.into());
        }
        if id == "worker" {
            agent.runtime_info = Some(
                serde_json::from_value(json!({
                    "provider":"claude","sessionId":null,"model":"haiku","thinkingOptionId":" high "
                }))
                .unwrap(),
            );
        }
        storage.upsert(agent).unwrap();
    }
    storage.flush().unwrap();
}

#[tokio::test]
async fn agent_directory_applies_visibility_and_active_scope_before_pagination() {
    let home = tempfile::tempdir().unwrap();
    seed_agent_directory(home.path());
    let daemon = start(home.path()).await;
    for (capable, limit, expected) in [
        (false, 2, vec!["worker", "normal"]),
        (true, 3, vec!["background", "worker", "normal"]),
    ] {
        let mut caps = json!({"owned_subscriptions":true});
        if capable {
            caps["background_agents"] = json!(true);
        }
        let mut client = Client::connect_with_capabilities(&daemon, None, caps).await;
        let page = client.request(json!({
            "type":"fetch_agents_request","scope":"active","page":{"limit":limit},
            "includeBackground":false,
            "filter":{"includeBackground":true,"includeInternal":true,"includeArchived":true,
                      "statuses":[],"projectKeys":[" "]}
        }), "fetch_agents_response").await;
        let ids: Vec<_> = page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["agent"]["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected, "{page}");
        assert_eq!(page["pageInfo"]["hasMore"], false);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_directory_updates_follow_runtime_thinking_and_workspace_visibility() {
    let home = tempfile::tempdir().unwrap();
    seed_agent_directory(home.path());
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut matching = Value::Null;
    for (inclusive, thinking, matches) in [
        (true, Value::Null, false),
        (false, json!("high"), false),
        (true, json!(" high "), true),
    ] {
        let page = client
            .request(
                json!({
                    "type":"fetch_agents_request","subscribe":{},"includeBackground":inclusive,
                    "filter":{"workspaceId":" hidden ","query":" claude/haiku ","cwd":home.path(),
                              "thinkingOptionId":thinking}
                }),
                "fetch_agents_response",
            )
            .await;
        assert_eq!(
            page["entries"].as_array().unwrap().len(),
            usize::from(matches),
            "{page}"
        );
        if matches {
            assert_eq!(
                page["entries"][0]["agent"]["effectiveThinkingOptionId"],
                "high"
            );
            matching = page["subscriptionId"].clone();
        }
    }
    // The mark handler awaits all agent broadcasts before replying on this socket.
    assert_eq!(
        client.mark(&json!("hidden")).await["markedAgentId"],
        "worker"
    );
    let updates: Vec<_> = client
        .events
        .iter()
        .filter(|m| m["type"] == "agent_update")
        .map(|m| &m["payload"])
        .collect();
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0]["subscriptionId"], matching);
    assert_eq!(updates[0]["agent"]["id"], "worker");
    assert_eq!(updates[0]["agent"]["requiresAttention"], true);
    daemon.shutdown().await.unwrap();
}

fn agent_file(home: &Path, cwd: &Path, id: &str) -> PathBuf {
    home.join("agents")
        .join(project_dir_name_from_cwd(cwd.to_str().unwrap()))
        .join(format!("{id}.json"))
}

#[tokio::test]
async fn attention_selects_newest_root_and_survives_restart() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    let sibling = client.directory(dir.path()).await;
    assert_ne!(id, sibling);
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    for (name, second) in [
        ("old", 0),
        ("new", 1),
        ("tie", 1),
        ("background", 2),
        ("child", 3),
        ("other", 4),
    ] {
        let mut agent = StoredAgentRecord::minimal(
            name,
            "claude",
            dir.path().to_str().unwrap(),
            format!("2026-01-01T00:00:0{second}.000Z"),
        );
        agent.workspace_id = Some(
            if name == "other" { &sibling } else { &id }
                .as_str()
                .unwrap()
                .to_owned(),
        );
        if name == "background" {
            agent.background = Some(true);
        }
        if name == "child" {
            agent
                .labels
                .insert("paseo.parent-agent-id".into(), "new".into());
        }
        storage.upsert(agent).unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client.subscribe().await;
    let sub = client
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(client.mark(&id).await["markedAgentId"], "new");
    let agent = client.event("agent_update").await;
    assert_eq!(agent["subscriptionId"], sub["subscriptionId"]);
    assert_eq!(agent["agent"]["id"], "new");
    assert_eq!(agent["agent"]["requiresAttention"], true);
    let update = client.event("workspace_update").await;
    assert_eq!(update["workspace"]["id"], id);
    assert_eq!(update["workspace"]["status"], "attention");
    let path = agent_file(home.path(), dir.path(), "new");
    let stored = read(&path);
    assert_eq!(stored["requiresAttention"], true);
    assert_eq!(stored["attentionReason"], "finished");
    assert!(
        stored["attentionTimestamp"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    assert_eq!(client.mark(&sibling).await["markedAgentId"], "other");
    assert_eq!(client.mark(&sibling).await["success"], false);
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let listing = client.subscribe().await;
    assert_eq!(listing["entries"].as_array().unwrap().len(), 2);
    assert!(
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["status"] == "attention")
    );
    let ids = json!([id, "missing"]);
    let reply = client.clear(&ids).await;
    assert_eq!(reply["workspaceId"], ids);
    assert_eq!(reply["clearedAgentIds"], json!(["new"]));
    assert_eq!(reply["success"], false);
    assert_eq!(reply["error"], "Workspace not found: missing");
    assert_eq!(
        reply["results"],
        json!([
            {"workspaceId":id,"success":true,"error":null,"clearedAgentIds":["new"]},
            {"workspaceId":"missing","success":false,"error":"Workspace not found: missing","clearedAgentIds":[]}
        ])
    );
    assert_eq!(
        client.event("workspace_update").await["workspace"]["status"],
        "done"
    );
    let cleared = read(&path);
    assert_eq!(cleared["requiresAttention"], false);
    for key in ["attentionReason", "attentionTimestamp"] {
        assert_eq!(cleared.get(key), Some(&Value::Null));
    }
    let single = client.clear(&sibling).await;
    assert_eq!(single["workspaceId"], sibling);
    assert_eq!(single["clearedAgentIds"], json!(["other"]));
    assert_eq!(single["success"], true);
    let stamp = client.archive(&id, false).await["archivedAt"].clone();
    assert!(stamp.is_string());
    assert_eq!(read(&path)["archivedAt"], stamp);
    assert!(read(agent_file(home.path(), dir.path(), "other"))["archivedAt"].is_null());
    assert_eq!(client.undo(&id).await["accepted"], true);
    assert!(read(&path)["archivedAt"].is_null());
    daemon.shutdown().await.unwrap();
}

fn configure_claude(home: &Path, executable: &Path) {
    fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[executable]}}}}).to_string(),
    )
    .unwrap();
}

// Hold the fake provider before its initialize handshake, leaving version
// probes alone. The release file makes concurrency assertions independent of
// how quickly the daemon starts another request.
fn pause_claude_launch(home: &Path) {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let wrapper = home.join("launch");
    let fake = fake_claude::find().expect("required integration test fixture");
    symlink(fake, wrapper.with_extension("fake")).unwrap();
    fs::write(
        &wrapper,
        r#"#!/bin/sh
# Model discovery is a non-persistent probe, not a workspace launch.
for arg in "$@"; do
    if [ "$arg" = "--no-session-persistence" ]; then
        exec "$0.fake" "$@"
    fi
done
if [ "$1" != "--version" ]; then
    echo started >> "$0.entered"
    i=0
    while [ ! -e "$0.release" ] && [ "$i" -lt 300 ]; do
        sleep 0.05
        i=$((i+1))
    done
fi
exec "$0.fake" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    configure_claude(home, &wrapper);
}

async fn wait_until(ready: impl Fn() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for daemon progress");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_waits_only_for_launches_in_the_target_workspace() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    pause_claude_launch(home.path());
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let mut other = Client::connect(&daemon, None).await;
    let mut archiver = Client::connect(&daemon, None).await;
    let id = creator.directory(dir.path()).await;
    let other_id = other.directory(unrelated.path()).await;
    let request = json!({
        "type":"agent.create.request", "workspaceId":id,
        "config":{"provider":"claude","cwd":unrelated.path()}
    });
    let launch =
        tokio::spawn(async move { creator.request(request, "agent.create.response").await });
    wait_until(|| home.path().join("launch.entered").exists()).await;
    let archive = tokio::spawn(async move { archiver.archive(&id, false).await });
    wait_until(|| registry(home.path())[0]["archivedAt"].is_string()).await;
    let unrelated_result = timeout(Duration::from_secs(4), other.archive(&other_id, false)).await;
    let blocked = !archive.is_finished() && !launch.is_finished();
    fs::write(home.path().join("launch.release"), "").unwrap();
    let created = launch.await.unwrap();
    let archived = archive.await.unwrap();
    assert!(unrelated_result.expect("unrelated archive stalled")["archivedAt"].is_string());
    assert!(blocked, "target archive must await its own launch");
    assert!(created["error"].is_null(), "{created}");
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let agent = created["agent"]["id"].as_str().unwrap();
    assert_eq!(
        read(agent_file(home.path(), dir.path(), agent))["archivedAt"],
        archived["archivedAt"]
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_launch_serializes_receipt_retries_without_blocking_provisioning() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    pause_claude_launch(home.path());
    let daemon = start(home.path()).await;
    let mut other = Client::connect(&daemon, None).await;
    let create = |mut client: Client| {
        let request = json!({
            "type":"workspace.create.request","idempotencyKey":"paused",
            "source":{"kind":"directory","path":dir.path()},
            "agent":{"config":{"provider":"claude","cwd":dir.path()}}
        });
        tokio::spawn(async move { client.request(request, "workspace.create.response").await })
    };
    let launch = create(Client::connect(&daemon, None).await);
    wait_until(|| home.path().join("launch.entered").exists()).await;
    let retry = create(Client::connect(&daemon, None).await);
    let result = timeout(Duration::from_secs(4), other.directory(unrelated.path())).await;
    let waiting = !launch.is_finished() && !retry.is_finished();
    fs::write(home.path().join("launch.release"), "").unwrap();
    let created = launch.await.unwrap();
    let replay = retry.await.unwrap();
    result.expect("independent provisioning stalled during launch");
    assert!(waiting, "both callers must wait for the launch");
    assert_eq!(created["creation"]["phase"], "completed", "{created}");
    assert_eq!(created["creation"], replay["creation"]);
    assert_eq!(registry(home.path()).as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(home.path().join("launch.entered"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn creation_without_agent_publishes_settled_status_with_or_without_naming_context() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut observer = Client::connect(&daemon, None).await;
    let subscription = observer.subscribe().await;
    let mut creator = Client::connect(&daemon, None).await;
    for naming in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut request = json!({
            "type":"workspace.create.request",
            "source":{"kind":"directory","path":dir.path()}
        });
        if naming {
            request["firstAgentContext"] = json!({"prompt":"Name this workspace"});
        }
        let created = creator.request(request, "workspace.create.response").await;
        assert!(created["error"].is_null(), "{created}");
        assert_eq!(created["workspace"]["status"], "done", "{created}");
        let update = observer.event("workspace_update").await;
        assert_eq!(update["subscriptionId"], subscription["subscriptionId"]);
        assert_eq!(update["workspace"]["id"], created["workspace"]["id"]);
        assert_eq!(update["workspace"]["status"], "done", "{update}");
        let causal = creator.event("workspace_update").await;
        assert_eq!(causal["workspace"], update["workspace"]);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn embedded_agent_publishes_settled_status_after_failed_and_idle_launch() {
    for failure in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let executable = if failure {
            home.path().join("missing-provider")
        } else {
            fake_claude::find().expect("required integration test fixture")
        };
        configure_claude(home.path(), &executable);
        let daemon = start(home.path()).await;
        let mut observer = Client::connect(&daemon, None).await;
        let subscription = observer.subscribe().await;
        let mut creator = Client::connect(&daemon, None).await;
        let created = creator
            .request(
                json!({
                    "type":"workspace.create.request",
                    "source":{"kind":"directory","path":dir.path()},
                    "agent":{"config":{"provider":"claude","cwd":dir.path()}}
                }),
                "workspace.create.response",
            )
            .await;
        assert_eq!(created["error"].is_string(), failure, "{created}");
        assert_eq!(created["agent"].is_null(), failure, "{created}");
        if failure {
            assert_eq!(created["creation"]["failedStage"], "agent", "{created}");
        }
        let id = &created["workspace"]["id"];
        for status in ["running", "done"] {
            let update = observer.event("workspace_update").await;
            assert_eq!(update["subscriptionId"], subscription["subscriptionId"]);
            assert_eq!(update["workspace"]["id"], *id);
            assert_eq!(update["workspace"]["status"], status, "{update}");
            let causal = creator.event("workspace_update").await;
            assert_eq!(causal["workspace"], update["workspace"]);
        }
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_running_agent_publishes_newer_workspace_message_time() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    configure_claude(home.path(), &fake_claude::find().unwrap());
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    let created = client
        .request(
            json!({
                "type":"agent.create.request","workspaceId":id,
                "config":{"provider":"claude","cwd":dir.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let mut observer = Client::connect(&daemon, None).await;
    let subscription = observer.subscribe().await;
    let mut previous = String::new();
    for text in ["start a turn", "steer this turn"] {
        let response = client
            .request(
                json!({
                    "type":"send_agent_message_request","agentId":created["agent"]["id"],
                    "text":text,"activeTurnBehavior":"steer"
                }),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(response["accepted"], true, "{response}");
        let update = observer.event("workspace_update").await;
        assert_eq!(update["subscriptionId"], subscription["subscriptionId"]);
        assert_eq!(update["workspace"]["id"], id);
        assert_eq!(update["workspace"]["status"], "running", "{update}");
        let timestamp = update["workspace"]["lastUserMessageAt"].as_str().unwrap();
        assert!(timestamp > previous.as_str(), "{previous} -> {timestamp}");
        previous = timestamp.to_owned();
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_stops_live_fake_agent_and_undo_restores_it() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required integration test fixture");
    configure_claude(home.path(), &fake);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    let created = client.request(json!({
        "type":"agent.create.request","config":{"provider":"claude","cwd":dir.path()},"workspaceId":id
    }),"agent.create.response").await;
    assert!(created["error"].is_null(), "{created}");
    let agent = &created["agent"]["id"];
    assert_eq!(client.mark(&id).await["markedAgentId"], *agent);
    assert_eq!(client.clear(&id).await["clearedAgentIds"], json!([agent]));
    client
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let result = client.archive(&id, false).await;
    assert!(result["archivedAt"].is_string(), "{result}");
    let removed = client.events.iter().any(|m| {
        m["type"] == "agent_update"
            && m["payload"]["kind"] == "remove"
            && m["payload"]["agentId"] == *agent
    });
    assert!(removed, "{:?}", client.events);
    let file = agent_file(home.path(), dir.path(), agent.as_str().unwrap());
    assert_eq!(read(&file)["archivedAt"], result["archivedAt"]);
    client.events.clear();
    assert_eq!(client.undo(&id).await["accepted"], true);
    assert_eq!(client.event("agent_update").await["agent"]["id"], *agent);
    assert!(read(file)["archivedAt"].is_null());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_closes_stale_agents_and_keeps_finished_and_error_attention() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let permission = client.directory(dir.path()).await;
    let running = client.directory(dir.path()).await;
    let initializing = client.directory(dir.path()).await;
    let finished = client.directory(dir.path()).await;
    let failed = client.directory(dir.path()).await;
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    let stamp = "2026-01-01T00:00:00.000Z";
    for (id, name, status) in [
        (&running, "ordinary", AgentStatus::Running),
        (&initializing, "starting", AgentStatus::Initializing),
    ] {
        let mut agent =
            StoredAgentRecord::minimal(name, "claude", dir.path().to_str().unwrap(), stamp);
        agent.workspace_id = Some(id.as_str().unwrap().to_owned());
        agent.last_status = status;
        storage.upsert(agent).unwrap();
    }
    for (id, name, reason, status) in [
        (
            &permission,
            "waiting",
            AttentionReason::Permission,
            AgentStatus::Running,
        ),
        (
            &finished,
            "unread",
            AttentionReason::Finished,
            AgentStatus::Running,
        ),
        (
            &failed,
            "failed",
            AttentionReason::Error,
            AgentStatus::Error,
        ),
    ] {
        let mut agent =
            StoredAgentRecord::minimal(name, "claude", dir.path().to_str().unwrap(), stamp);
        agent.workspace_id = Some(id.as_str().unwrap().to_owned());
        agent.last_status = status;
        agent.requires_attention = Some(true);
        agent.attention_reason = OptionalNullable::Value(reason);
        agent.attention_timestamp = OptionalNullable::Value(stamp.to_owned());
        storage.upsert(agent).unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let listing = client.subscribe().await;
    let entries = listing["entries"].as_array().unwrap();
    for (id, expected) in [
        (&permission, "done"),
        (&running, "done"),
        (&initializing, "done"),
        (&finished, "attention"),
        (&failed, "failed"),
    ] {
        assert_eq!(
            entries.iter().find(|row| &row["id"] == id).unwrap()["status"],
            expected
        );
    }
    let recovered = read(agent_file(home.path(), dir.path(), "waiting"));
    assert_eq!(recovered["requiresAttention"], false);
    assert!(recovered["attentionReason"].is_null());
    assert!(recovered["attentionTimestamp"].is_null());
    assert_eq!(recovered["lastStatus"], "closed");
    for (id, name) in [(&running, "ordinary"), (&initializing, "starting")] {
        assert_eq!(
            read(agent_file(home.path(), dir.path(), name))["lastStatus"],
            "closed"
        );
        assert_eq!(client.mark(id).await["markedAgentId"], name);
    }
    for (name, reason) in [("unread", "finished"), ("failed", "error")] {
        let record = read(agent_file(home.path(), dir.path(), name));
        assert_eq!(record["attentionReason"], reason);
        assert_eq!(record["attentionTimestamp"], stamp);
    }
    assert_eq!(client.mark(&permission).await["markedAgentId"], "waiting");
    assert_eq!(
        client.clear(&permission).await["clearedAgentIds"],
        json!(["waiting"])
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

#[tokio::test]
async fn slow_archive_allows_listing_creation_and_another_project_archive() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let slow = repository();
    let fast = repository();
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required integration test fixture");
    configure_claude(home.path(), &fake);
    let daemon = start(home.path()).await;
    let mut first = Client::connect(&daemon, None).await;
    let mut other = Client::connect(&daemon, None).await;
    let a = first
        .create(json!({"kind":"worktree","cwd":slow.path(),"worktreeSlug":"slow"}))
        .await;
    let b = first
        .create(json!({"kind":"worktree","cwd":fast.path(),"worktreeSlug":"fast"}))
        .await;

    // Pause Git status in this repository only. Synchronize on the hook's
    // entry, so the test doesn't depend on the relative speed of two Git runs.
    let hook = slow.path().join(".git/pause-status");
    fs::write(
        &hook,
        r#"#!/bin/sh
touch "$0.entered"
i=0
while [ ! -e "$0.release" ] && [ "$i" -lt 400 ]; do
    sleep 0.05
    i=$((i+1))
done
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        slow.path(),
        &["config", "core.fsmonitor", hook.to_str().unwrap()],
    );
    let archive = tokio::spawn(async move { first.archive(&a["id"], false).await });
    let concurrent = timeout(Duration::from_secs(10), async {
        while !hook.with_extension("entered").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            other.subscribe().await["entries"].as_array().unwrap().len(),
            2
        );
        let id = other.directory(dir.path()).await;
        let agent = other
            .request(
                json!({
                    "type":"agent.create.request","workspaceId":id,
                    "config":{"provider":"claude","cwd":dir.path()}
                }),
                "agent.create.response",
            )
            .await;
        assert!(agent["agent"]["id"].is_string(), "{agent}");
        let removed = other.archive(&b["id"], false).await;
        assert_eq!(removed["removedDirectory"], true, "{removed}");
        assert!(!archive.is_finished());
    })
    .await;
    fs::write(hook.with_extension("release"), "").unwrap();
    let result = archive.await.unwrap();
    concurrent.expect("unrelated requests blocked during Git preflight");
    assert_eq!(result["removedDirectory"], true, "{result}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_retry_finishes_interrupted_agent_teardown_before_removal() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"interrupted"}))
        .await;
    let path = workspace["workspaceDirectory"].as_str().unwrap();
    let root = Path::new(path);
    let id = &workspace["id"];
    let sibling = client.directory(root).await;
    daemon.shutdown().await.unwrap();

    // Crash after the workspace and first agent are stamped. An independently
    // archived agent must retain its earlier timestamp across retry and undo.
    let stamp = "2026-01-02T00:00:00.000Z";
    let prior = "2026-01-01T00:00:00.000Z";
    let mut records = registry(home.path());
    records[0]["archivedAt"] = json!(stamp);
    records[0]["head"] = json!(git(root, &["symbolic-ref", "HEAD"]));
    fs::write(
        home.path().join("projects/workspaces.v2.json"),
        records.to_string(),
    )
    .unwrap();
    let storage = AgentStorage::new(home.path().join("agents"));
    for (name, archived) in [
        ("first", Some(stamp)),
        ("pending", None),
        ("older", Some(prior)),
    ] {
        let mut record = StoredAgentRecord::minimal(name, "claude", path, prior);
        record.workspace_id = Some(id.as_str().unwrap().to_owned());
        if let Some(at) = archived {
            record.archived_at = OptionalNullable::Value(at.to_owned());
        }
        storage.upsert(record).unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let retained = client.archive(&sibling, true).await;
    assert_eq!(retained["removedDirectory"], false, "{retained}");
    assert!(
        retained["directoryLeftBehind"]["reason"]
            .as_str()
            .unwrap()
            .contains("active agents")
    );
    assert!(root.join(".git").is_file());
    let pending = agent_file(home.path(), root, "pending");
    // Block the pending agent's atomic write. Even a forced retry must leave
    // the checkout and the original archive stamp intact on this failure.
    let saved = pending.with_extension("saved");
    fs::rename(&pending, &saved).unwrap();
    fs::create_dir(&pending).unwrap();
    let blocked = client.archive(id, true).await;
    fs::remove_dir(&pending).unwrap();
    fs::rename(&saved, &pending).unwrap();
    assert!(blocked["error"].is_string(), "{blocked}");
    assert!(root.join(".git").is_file());
    assert_eq!(registry(home.path())[0]["archivedAt"], stamp);

    let archived = client.archive(id, false).await;
    assert_eq!(archived["archivedAt"], stamp, "{archived}");
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert!(!root.exists());
    let agent_stamp = |name| read(agent_file(home.path(), root, name))["archivedAt"].clone();
    assert_eq!(agent_stamp("first"), stamp);
    assert_eq!(agent_stamp("pending"), stamp);
    assert_eq!(agent_stamp("older"), prior);
    assert_eq!(client.undo(id).await["accepted"], true);
    assert!(agent_stamp("first").is_null());
    assert!(agent_stamp("pending").is_null());
    assert_eq!(agent_stamp("older"), prior);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_undo_retries_partial_agent_restore_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"retry-undo"}))
        .await;
    let id = &workspace["id"];
    let path = workspace["workspaceDirectory"].as_str().unwrap();
    let root = Path::new(path);
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    let prior = "2026-01-01T00:00:00.000Z";
    for name in ["first", "pending", "prior"] {
        let mut record = StoredAgentRecord::minimal(name, "claude", path, prior);
        record.workspace_id = Some(id.as_str().unwrap().to_owned());
        if name == "prior" {
            record.archived_at = OptionalNullable::Value(prior.to_owned());
        }
        storage.upsert(record).unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let archived = client.archive(id, false).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    let stamp = &archived["archivedAt"];
    assert!(stamp.is_string());

    // Storage loads agent files in name order. Block the second write after
    // the first agent and the checkout have already been restored.
    let agent_stamp = |name| read(agent_file(home.path(), root, name))["archivedAt"].clone();
    let pending = agent_file(home.path(), root, "pending");
    let saved = pending.with_extension("saved");
    fs::rename(&pending, &saved).unwrap();
    fs::create_dir(&pending).unwrap();
    let failed = client.undo(id).await;
    fs::remove_dir(&pending).unwrap();
    fs::rename(&saved, &pending).unwrap();
    assert_eq!(failed["accepted"], false, "{failed}");
    assert!(failed["error"].is_string());
    assert!(root.join(".git").is_file());
    assert!(agent_stamp("first").is_null());
    assert_eq!(&agent_stamp("pending"), stamp);
    assert_eq!(&registry(home.path())[0]["archivedAt"], stamp);
    assert_eq!(client.subscribe().await["entries"], json!([]));
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let undo = client.undo(id).await;
    assert_eq!(undo["accepted"], true, "{undo}");
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    assert!(agent_stamp("first").is_null());
    assert!(agent_stamp("pending").is_null());
    assert_eq!(agent_stamp("prior"), prior);
    assert_eq!(&client.subscribe().await["entries"][0]["id"], id);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn simultaneous_sibling_archives_remove_the_checkout_once() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut first = Client::connect(&daemon, None).await;
    let mut second = Client::connect(&daemon, None).await;
    let a = first
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"shared"}))
        .await;
    let path = Path::new(a["workspaceDirectory"].as_str().unwrap());
    let b = second.directory(path).await;
    let (left, right) = tokio::join!(first.archive(&a["id"], false), second.archive(&b, false));
    for reply in [&left, &right] {
        assert!(reply["archivedAt"].is_string(), "{reply}");
        assert!(reply.get("directoryLeftBehind").is_none(), "{reply}");
    }
    assert_ne!(left["removedDirectory"], right["removedDirectory"]);
    assert!(!path.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn forced_archive_preserves_a_manual_replacement_and_undo_rejects_it() {
    let home = tempfile::tempdir().unwrap();
    configure_claude(home.path(), &fake_claude::find().unwrap());
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"reused"}))
        .await;
    let path = workspace["workspaceDirectory"].as_str().unwrap();
    let root = Path::new(path);
    assert!(paseo_core::workspace_provisioning::has_paseo_worktree_metadata(root));
    let created = client
        .request(
            json!({
                "type":"agent.create.request", "workspaceId":workspace["id"],
                "config":{"provider":"claude","cwd":path}
            }),
            "agent.create.response",
        )
        .await;
    let file = agent_file(home.path(), root, created["agent"]["id"].as_str().unwrap());
    git(repo.path(), &["worktree", "remove", path]);
    git(repo.path(), &["worktree", "add", path, "reused"]);
    assert!(!paseo_core::workspace_provisioning::has_paseo_worktree_metadata(root));
    fs::write(root.join("manual"), "keep me").unwrap();
    let archived = client.archive(&workspace["id"], true).await;
    assert!(archived["error"].is_null(), "{archived}");
    assert!(archived["archivedAt"].is_string(), "{archived}");
    assert_eq!(
        registry(home.path())[0]["archivedAt"],
        archived["archivedAt"]
    );
    assert_eq!(archived["removedDirectory"], false);
    assert_eq!(archived["directoryLeftBehind"]["path"], path);
    let undo = client.undo(&workspace["id"]).await;
    assert_eq!(undo["accepted"], false, "{undo}");
    assert!(undo["error"].is_string());
    assert_eq!(
        registry(home.path())[0]["archivedAt"],
        archived["archivedAt"]
    );
    assert_eq!(read(file)["archivedAt"], archived["archivedAt"]);
    assert_eq!(fs::read_to_string(root.join("manual")).unwrap(), "keep me");
    assert_eq!(git(root, &["branch", "--show-current"]), "reused");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn worktree_archive_rechecks_dirty_shared_and_external_checkouts() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let source = |slug| json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":slug});
    let clean = client.create(source("clean")).await;
    let path = Path::new(clean["workspaceDirectory"].as_str().unwrap());
    assert!(path.is_dir());
    let sibling = client.directory(path).await;
    let kept = client.archive(&clean["id"], true).await;
    assert_eq!(kept["removedDirectory"], false, "{kept}");
    assert!(kept.get("directoryLeftBehind").is_none());
    assert!(path.is_dir());
    let removed = client.archive(&sibling, false).await;
    assert_eq!(removed["removedDirectory"], true, "{removed}");
    assert!(!path.exists());
    let undo = client.undo(&sibling).await;
    assert_eq!(undo["accepted"], true, "{undo}");
    assert_eq!(git(path, &["symbolic-ref", "HEAD"]), "refs/heads/clean");
    assert!(paseo_core::workspace_provisioning::has_paseo_worktree_metadata(path));
    git(path, &["switch", "--detach"]);
    let wrong_head = client.undo(&clean["id"]).await;
    assert_eq!(wrong_head["accepted"], false, "{wrong_head}");
    assert_eq!(registry(home.path())[0]["archivedAt"], kept["archivedAt"]);
    git(path, &["switch", "clean"]);
    assert_eq!(client.undo(&clean["id"]).await["accepted"], true);
    assert_eq!(registry(home.path())[0]["head"], "refs/heads/clean");

    let dirty = client.create(source("dirty")).await;
    let path = Path::new(dirty["workspaceDirectory"].as_str().unwrap());
    assert_eq!(client.checkout_status(path).await["isDirty"], false);
    fs::write(path.join("untracked"), "local edits").unwrap();
    assert_eq!(client.checkout_status(path).await["isDirty"], true);
    let kept = client.archive(&dirty["id"], false).await;
    assert!(kept["archivedAt"].is_null(), "{kept}");
    assert_eq!(kept["error"], "The worktree has uncommitted changes.");
    assert!(
        registry(home.path())
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["workspaceId"] == dirty["id"])
            .unwrap()["archivedAt"]
            .is_null()
    );
    assert_eq!(
        fs::read_to_string(path.join("untracked")).unwrap(),
        "local edits"
    );
    assert_eq!(
        client.archive(&dirty["id"], true).await["removedDirectory"],
        true
    );
    assert!(!path.exists());

    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("manual");
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "-b",
            "manual",
            external.to_str().unwrap(),
        ],
    );
    let id = client.directory(&external).await;
    assert_eq!(client.archive(&id, true).await["removedDirectory"], false);
    assert!(external.join(".git").is_file());
    assert_eq!(client.undo(&id).await["accepted"], true);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_preserves_nested_linked_worktrees_even_with_force() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let other = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for (slug, source, force) in [("forced", &repo, true), ("ignored", &other, false)] {
        let workspace = client
            .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":slug}))
            .await;
        let path = workspace["workspaceDirectory"].as_str().unwrap();
        let root = Path::new(path).canonicalize().unwrap();
        let nested = root.join("local/nested checkout");
        if !force {
            fs::write(repo.path().join(".git/info/exclude"), "/local/\n").unwrap();
        }
        git(
            source.path(),
            &["worktree", "add", "--detach", nested.to_str().unwrap()],
        );
        fs::write(nested.join("unsaved"), "keep me").unwrap();
        let archived = client.archive(&workspace["id"], force).await;
        assert!(archived["error"].is_null(), "{archived}");
        assert!(archived["archivedAt"].is_string());
        assert_eq!(archived["removedDirectory"], false, "{archived}");
        assert_eq!(
            archived["directoryLeftBehind"],
            json!({
                "path": path,
                "reason": format!("Refusing to delete worktree {}: contains nested Git worktree {}", root.display(), nested.display())
            })
        );
        assert_eq!(
            fs::read_to_string(nested.join("unsaved")).unwrap(),
            "keep me"
        );
        assert_eq!(client.undo(&workspace["id"]).await["accepted"], true);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_removes_worktrees_that_git_alone_refuses_or_leaves_behind() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let library = repository();
    git(
        repo.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            library.path().to_str().unwrap(),
            "library",
        ],
    );
    commit(repo.path());
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let source = |slug| json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":slug});

    // Git refuses to remove even a clean checkout with an initialized submodule.
    let clean = client.create(source("submodule")).await;
    let path = Path::new(clean["workspaceDirectory"].as_str().unwrap());
    git(
        path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    );
    assert!(path.join("library/.git").is_file());
    let removed = client.archive(&clean["id"], false).await;
    assert_eq!(removed["removedDirectory"], true, "{removed}");
    assert!(!path.exists());

    // A forced archive also finishes when Git itself refuses the removal.
    let locked = client.create(source("locked")).await;
    let path = Path::new(locked["workspaceDirectory"].as_str().unwrap());
    git(repo.path(), &["worktree", "lock", path.to_str().unwrap()]);
    let removed = client.archive(&locked["id"], true).await;
    assert_eq!(removed["removedDirectory"], true, "{removed}");
    assert!(!path.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn forced_archive_keeps_checkout_when_head_cannot_be_pinned() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"blocked-ref"}))
        .await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    // A ref at the parent name prevents Git from creating the per-commit ref.
    git(
        repo.path(),
        &["update-ref", "refs/paseo/kept-commits", "HEAD"],
    );
    fs::write(path.join("edits"), "keep me").unwrap();
    let archived = client.archive(&workspace["id"], true).await;
    assert_eq!(archived["removedDirectory"], false, "{archived}");
    assert_eq!(archived["directoryLeftBehind"]["path"], json!(path));
    assert!(
        archived["directoryLeftBehind"]["reason"]
            .as_str()
            .unwrap()
            .contains("refs/paseo/kept-commits")
    );
    assert_eq!(fs::read_to_string(path.join("edits")).unwrap(), "keep me");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unforced_archive_matches_git_for_ignored_files_and_undo_restores_detached_head() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    fs::write(repo.path().join(".gitignore"), ".env\n").unwrap();
    git(repo.path(), &["add", ".gitignore"]);
    commit(repo.path());
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"ignored"}))
        .await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    git(path, &["checkout", "--detach"]);
    commit(path);
    let head = git(path, &["rev-parse", "HEAD"]);
    fs::write(path.join(".env"), "ignored").unwrap();
    assert_eq!(client.checkout_status(path).await["isDirty"], false);
    let archived = client.archive(&workspace["id"], false).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert!(!path.exists());
    assert_eq!(registry(home.path())[0]["head"], head);
    daemon.shutdown().await.unwrap();

    let kept = format!("refs/paseo/kept-commits/{head}");
    assert_eq!(
        git(repo.path(), &["show-ref", "--verify", "--hash", &kept]),
        head
    );
    git(repo.path(), &["reflog", "expire", "--expire=now", "--all"]);
    git(repo.path(), &["gc", "--prune=now"]);

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let undo = client.undo(&workspace["id"]).await;
    assert_eq!(undo["accepted"], true, "{undo}");
    assert_eq!(git(path, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(path, &["branch", "--show-current"]), "");
    assert!(path.join(".gitignore").is_file());
    assert!(!path.join(".env").exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_status_does_not_reuse_cached_clean_worktree() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"broken"}))
        .await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert_eq!(client.checkout_status(path).await["isDirty"], false);
    let admin = git(path, &["rev-parse", "--absolute-git-dir"]);
    fs::write(Path::new(&admin).join("index"), "not an index").unwrap();
    let status = client.checkout_status(path).await;
    assert!(status["isDirty"].is_null(), "{status}");
    assert_eq!(status["error"]["code"], "UNKNOWN", "{status}");
    let refused = client.archive(&workspace["id"], false).await;
    assert!(refused["error"].is_string(), "{refused}");
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    assert!(path.is_dir());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn fresh_archive_preflight_protects_agents_and_rechecks_unpushed_commits() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = client
        .create(json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"ahead"}))
        .await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    let id = &workspace["id"];
    daemon.shutdown().await.unwrap();
    let mut agent = StoredAgentRecord::minimal(
        "saved",
        "claude",
        path.to_str().unwrap(),
        "2026-01-01T00:00:00.000Z",
    );
    agent.workspace_id = Some(id.as_str().unwrap().to_owned());
    AgentStorage::new(home.path().join("agents"))
        .upsert(agent)
        .unwrap();
    let file = agent_file(home.path(), path, "saved");

    git(path, &["branch", "--set-upstream-to=main"]);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let initial = client.checkout_status(path).await;
    assert_eq!(initial["aheadOfOrigin"].as_f64(), Some(0.0), "{initial}");
    fs::write(path.join("untracked"), "keep").unwrap();
    assert!(client.archive(id, false).await["error"].is_string());
    assert!(read(&file)["archivedAt"].is_null());
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    git(path, &["add", "untracked"]);
    commit(path);
    let refused = client.archive(id, false).await;
    assert!(
        refused["error"].as_str().unwrap().contains("unpushed"),
        "{refused}"
    );
    assert!(read(&file)["archivedAt"].is_null());
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    let fresh = client.checkout_status(path).await;
    assert_eq!(fresh["aheadOfOrigin"].as_f64(), Some(1.0), "{fresh}");
    assert_eq!(fresh["isDirty"], false);
    // Upstream only sets force for dirty worktrees, even after confirming ahead commits.
    let archived = client.archive(id, false).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert_eq!(read(&file)["archivedAt"], archived["archivedAt"]);
    assert!(!path.exists());

    let other = tempfile::tempdir().unwrap();
    let conflict = other.path().join("conflict");
    git(
        repo.path(),
        &["worktree", "add", conflict.to_str().unwrap(), "ahead"],
    );
    assert_eq!(client.undo(id).await["accepted"], false);
    assert_eq!(read(&file)["archivedAt"], archived["archivedAt"]);
    assert_eq!(
        registry(home.path())[0]["archivedAt"],
        archived["archivedAt"]
    );
    git(
        repo.path(),
        &["worktree", "remove", conflict.to_str().unwrap()],
    );
    assert_eq!(client.undo(id).await["accepted"], true);
    assert_eq!(fs::read_to_string(path.join("untracked")).unwrap(), "keep");
    assert!(read(&file)["archivedAt"].is_null());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn immediate_undo_is_ordered_after_archive() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.directory(dir.path()).await;
    for (kind, request_id) in [
        ("archive_workspace_request", "archive"),
        ("workspace.archive.undo.request", "undo"),
    ] {
        let frame = json!({"type":"session","message":{
            "type":kind,"requestId":request_id,"workspaceId":id
        }});
        client
            .socket
            .feed(Message::text(frame.to_string()))
            .await
            .unwrap();
    }
    client.socket.flush().await.unwrap();
    let archive = client.event("archive_workspace_response").await;
    if archive["canceled"] == true {
        assert_eq!(archive["error"], "Workspace archive was undone");
        assert!(archive["archivedAt"].is_null());
    } else {
        // The archive can also finish before the second frame is read.
        assert!(archive["archivedAt"].is_string(), "{archive}");
    }
    assert_eq!(
        client.event("workspace.archive.undo.response").await["accepted"],
        true
    );
    assert_eq!(client.subscribe().await["entries"][0]["id"], id);
    assert!(registry(home.path())[0]["archivedAt"].is_null());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_tab_actions_persist_and_notify_only_the_selected_agent() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace_id = client.directory(dir.path()).await;
    daemon.shutdown().await.unwrap();

    let storage = AgentStorage::new(home.path().join("agents"));
    for id in ["first", "second"] {
        let mut record = StoredAgentRecord::minimal(
            id,
            "claude",
            dir.path().to_str().unwrap(),
            "2026-01-01T00:00:00.000Z",
        );
        record.workspace_id = Some(workspace_id.as_str().unwrap().to_owned());
        record.labels.insert("keep".into(), "yes".into());
        storage.upsert(record).unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let first = agent_file(home.path(), dir.path(), "first");
    let second = agent_file(home.path(), dir.path(), "second");
    let before = read(&second);
    let listing = client
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(listing["entries"].as_array().unwrap().len(), 2, "{listing}");
    let ack = client.request(
        json!({"type":"update_agent_request","agentId":"first","name":" \u{feff} New title \u{feff} ","labels":{"add":"ok"}}),
        "update_agent_response",
    ).await;
    assert_eq!(ack["agentId"], "first");
    assert_eq!(ack["accepted"], true);
    assert_eq!(ack.get("error"), Some(&Value::Null));
    let update = client.event("agent_update").await;
    assert_eq!(update["subscriptionId"], listing["subscriptionId"]);
    assert_eq!(update["agent"]["id"], "first");
    assert_eq!(update["agent"]["title"], "New title");
    assert_eq!(update["agent"]["labels"], json!({"keep":"yes","add":"ok"}));
    assert_eq!(read(&first)["title"], "New title");

    let archive = json!({"type":"archive_agent_request","agentId":"first"});
    let reply = client.request(archive.clone(), "agent_archived").await;
    assert_eq!(reply["agentId"], "first");
    assert!(reply["archivedAt"].is_string());
    assert_eq!(read(&first)["archivedAt"], reply["archivedAt"]);
    let removal = client.event("agent_update").await;
    assert_eq!(removal["subscriptionId"], listing["subscriptionId"]);
    assert_eq!(removal["kind"], "remove");
    assert_eq!(removal["agentId"], "first");
    assert_eq!(
        client.request(archive, "agent_archived").await["archivedAt"],
        reply["archivedAt"]
    );
    assert_eq!(read(second), before);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_tab_actions_errors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let error = client
        .request(
            json!({"type":"archive_agent_request","agentId":"missing"}),
            "rpc_error",
        )
        .await;
    assert_eq!(error["requestType"], "archive_agent_request");
    assert_eq!(error["code"], "handler_error");
    assert_eq!(error["error"], "Request failed: Unknown agent 'missing'");
    for (name, expected) in [
        ("title", "Agent not found: missing"),
        (
            " \u{feff} ",
            "Nothing to update (provide name and/or labels)",
        ),
    ] {
        let ack = client
            .request(
                json!({"type":"update_agent_request","agentId":"missing","name":name}),
                "update_agent_response",
            )
            .await;
        assert_eq!(ack["accepted"], false);
        assert_eq!(ack["error"], expected);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_agent_settles_live_turn_and_publishes_workspace_status() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    configure_claude(
        home.path(),
        &fake_claude::find().expect("required integration test fixture"),
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect_as(&daemon, None, false).await;
    let id = client.directory(dir.path()).await;
    let created = client
        .request(
            json!({
                "type":"agent.create.request","workspaceId":id,
                "config":{"provider":"claude","cwd":dir.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let agent = &created["agent"]["id"];
    client.subscribe().await;
    client
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let sent = client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":agent,"text":"first"
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    while client.event("agent_stream").await["event"]["type"] != "turn_started" {}
    let queued = client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":agent,"messageId":"queued",
                "text":"second","activeTurnBehavior":"queue"
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    client.events.clear();
    let reply = client
        .request(
            json!({"type":"archive_agent_request","agentId":agent}),
            "agent_archived",
        )
        .await;
    assert!(reply["archivedAt"].is_string());
    let events = &client.events;
    let canceled = events
        .iter()
        .position(|m| {
            m["type"] == "agent_stream" && m["payload"]["event"]["type"] == "turn_canceled"
        })
        .expect("turn canceled");
    let removed = events
        .iter()
        .position(|m| m["type"] == "agent_update" && m["payload"]["kind"] == "remove")
        .expect("agent removed");
    assert!(canceled < removed);
    assert!(
        !events
            .iter()
            .any(|m| m["payload"]["event"]["type"] == "turn_started")
    );
    assert!(
        events[removed + 1..]
            .iter()
            .any(|m| m["type"] == "workspace_update"
                && m["payload"]["workspace"]["id"] == id
                && m["payload"]["workspace"]["status"] == "done"),
        "{events:?}"
    );
    daemon.shutdown().await.unwrap();
}
