use std::{path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
        assert_eq!(features["projectRemove"], true);
        assert_eq!(features["projectCustomIcon"], true);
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

    async fn directory(&mut self, path: &Path) -> Value {
        let reply=self.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":path}}),"workspace.create.response").await;
        assert!(reply["error"].is_null(), "{reply}");
        self.events.clear();
        reply["workspace"].clone()
    }

    async fn subscribe(&mut self) -> Value {
        self.request(
            json!({"type":"session.events.set_subscription.request","events":["project.update"]}),
            "session.events.set_subscription.response",
        )
        .await["subscriptionId"]
            .clone()
    }

    async fn projects(&mut self) -> Value {
        self.request(
            json!({"type":"project.list.request"}),
            "project.list.response",
        )
        .await["projects"]
            .clone()
    }

    async fn rename(&mut self, id: &Value, name: Value) -> Value {
        self.request(
            json!({"type":"project.rename.request","projectId":id,"customName":name}),
            "project.rename.response",
        )
        .await
    }

    async fn set_icon(&mut self, id: &Value, source: Value) -> Value {
        self.request(
            json!({"type":"project.icon.set.request","projectId":id,"source":source}),
            "project.icon.set.response",
        )
        .await
    }

    async fn icon(&mut self, id: &Value) -> Value {
        let reply = self
            .request(
                json!({"type":"project.icon.get.request","projectId":id}),
                "project.icon.get.response",
            )
            .await;
        assert!(reply["error"].is_null(), "{reply}");
        reply["icon"].clone()
    }

    async fn remove(&mut self, id: &Value) -> Value {
        self.request(
            json!({"type":"project.remove.request","projectId":id}),
            "project.remove.response",
        )
        .await
    }
}

#[tokio::test]
async fn rename_refreshes_workspaces_and_delivers_once_per_interested_client() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, json!({})).await;
    let ws = writer.directory(dir.path()).await;
    let id = &ws["projectId"];
    let mut explicit = Client::connect(&daemon, json!({"owned_subscriptions":true})).await;
    let tag = explicit.subscribe().await;
    assert!(tag.is_string());
    explicit
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let mut legacy = Client::connect(&daemon, json!({"project_updates":true})).await;
    let mut modern = Client::connect(
        &daemon,
        json!({"project_updates":true,"explicit_event_subscriptions":true}),
    )
    .await;
    let missing = writer.rename(&json!("missing"), json!("name")).await;
    assert_eq!(missing["accepted"], false);
    assert!(missing["error"].is_string());
    for (input, expected) in [
        (json!("  Renamed  "), json!("Renamed")),
        (json!("   "), Value::Null),
        (json!("Again"), json!("Again")),
        (Value::Null, Value::Null),
    ] {
        let response = writer.rename(id, input).await;
        assert_eq!(response["accepted"], true, "{response}");
        assert_eq!(response["customName"], expected);
        let name = if expected.is_null() {
            &ws["projectDisplayName"]
        } else {
            &expected
        };
        let update = explicit.event("project.update").await;
        assert_eq!(update["subscriptionId"], tag);
        assert_eq!(update["project"]["projectDisplayName"], *name);
        assert_eq!(update["project"]["projectCustomName"], expected);
        let implicit = legacy.event("project.update").await;
        assert!(implicit.get("subscriptionId").is_none());
        assert_eq!(implicit["project"], update["project"]);
        assert_eq!(
            explicit.event("workspace_update").await["workspace"]["projectDisplayName"],
            *name
        );
    }
    // A list round-trip drains earlier queued events without a timing-based sleep.
    for client in [&mut writer, &mut modern, &mut explicit, &mut legacy] {
        assert_eq!(
            client.projects().await[0]["projectDisplayName"],
            ws["projectDisplayName"]
        );
        assert!(!client.events.iter().any(|e| e["type"] == "project.update"));
    }
    legacy.subscribe().await;
    writer.rename(id, json!("Subscribed")).await;
    let event = legacy.event("project.update").await;
    assert!(event.get("subscriptionId").is_none());
    assert_eq!(event["project"]["projectDisplayName"], "Subscribed");
    legacy.projects().await;
    assert!(!legacy.events.iter().any(|e| e["type"] == "project.update"));
    daemon.shutdown().await.unwrap();
}

// Generated grayscale PNGs with valid IHDR, compressed IDAT and IEND chunks.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
const RECTANGLE: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAACCAAAAAC86un7AAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

fn upload(data: &str) -> Value {
    json!({"type":"upload","data":data})
}

fn icon_file(home: &Path, id: &Value) -> std::path::PathBuf {
    let hash = Sha256::digest(id.as_str().unwrap().as_bytes());
    home.join("projects/icons").join(format!("{hash:x}.bin"))
}

#[tokio::test]
async fn custom_icon_round_trip_validation_and_automatic() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let ws = client.directory(dir.path()).await;
    let id = &ws["projectId"];
    let file = icon_file(home.path(), id);
    client.subscribe().await;
    let set = client.set_icon(id, upload(PNG)).await;
    assert_eq!(set["accepted"], true, "{set}");
    assert!(file.is_file());
    let project = &client.event("project.update").await["project"];
    let rev = &project["projectCustomIconRevision"];
    uuid::Uuid::parse_str(rev.as_str().unwrap()).unwrap();
    let hash = Sha256::digest(format!("image/png\0{PNG}"));
    assert_eq!(project["projectIconRevision"], format!("custom:{hash:x}"));
    let favicon = dir.path().join("favicon.png");
    std::fs::copy(&file, &favicon).unwrap();
    let automatic = format!("automatic:{hash:x}");
    assert_eq!(
        client.projects().await[0]["projectCustomIconRevision"],
        *rev
    );
    let expected = json!({"data":PNG,"mimeType":"image/png"});
    assert_eq!(client.icon(id).await, expected);
    std::fs::create_dir(dir.path().join("public")).unwrap();
    let svg = dir.path().join("public/favicon.svg");
    std::fs::write(&svg, "<svg/>").unwrap();
    let legacy = client
        .request(
            json!({"type":"project_icon_request","cwd":ws["workspaceDirectory"]}),
            "project_icon_response",
        )
        .await;
    assert_eq!(
        legacy["icon"],
        json!({"mimeType":"image/svg+xml","data":"PHN2Zy8+"}),
        "{legacy}"
    );
    std::fs::remove_file(svg).unwrap();
    let oversized = format!("{}{}", &PNG[..PNG.len() - 4], "AAAA".repeat(175_000));
    for data in [RECTANGLE, "Z2FyYmFnZQ==", &oversized] {
        let reply = client.set_icon(id, upload(data)).await;
        assert_eq!(reply["accepted"], false, "{reply}");
        assert!(reply["error"].is_string());
    }
    assert_eq!(client.icon(id).await, expected);
    std::fs::write(&file, b"invalid").unwrap();
    let missing = format!("custom:none:{}", rev.as_str().unwrap());
    assert_eq!(client.projects().await[0]["projectIconRevision"], missing);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(client.projects().await[0]["projectIconRevision"], missing);
    assert_eq!(
        client.set_icon(id, json!({"type":"automatic"})).await["accepted"],
        true
    );
    let cleared = &client.event("project.update").await["project"];
    assert!(cleared["projectCustomIconRevision"].is_null());
    assert_eq!(cleared["projectIconRevision"], automatic);
    assert_eq!(client.projects().await[0]["projectIconRevision"], automatic);
    assert_eq!(client.icon(id).await, expected);
    std::fs::write(favicon, vec![0; 32 * 1024 + 1]).unwrap();
    assert_eq!(
        client.projects().await[0]["projectIconRevision"],
        "automatic:none:v1"
    );
    assert!(client.icon(id).await.is_null());
    assert!(!file.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_icon_search_allows_worktrees_and_blocks_daemon_state() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let worktree = home.path().join("worktrees/repo/branch");
    let state = home.path().join("projects/icons");
    for dir in [&worktree, &state] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("favicon.svg"), "<svg/>").unwrap();
        let reply = client
            .request(
                json!({"type":"project_icon_request","cwd":dir}),
                "project_icon_response",
            )
            .await;
        if dir == &worktree {
            assert_eq!(reply["icon"]["data"], "PHN2Zy8+");
        } else {
            assert!(reply["icon"].is_null(), "{reply}");
        }
    }
    daemon.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_icon_search_checks_symlink_targets() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    std::fs::create_dir(dir.path().join("public")).unwrap();
    let link = dir.path().join("public/favicon.svg");
    let request = json!({"type":"project_icon_request","cwd":dir.path()});
    let blocked = home.path().join("private.svg");
    std::fs::write(&blocked, "<svg/>").unwrap();
    symlink(blocked, &link).unwrap();
    let reply = client
        .request(request.clone(), "project_icon_response")
        .await;
    assert!(reply["icon"].is_null(), "{reply}");
    std::fs::remove_file(&link).unwrap();
    std::fs::write(dir.path().join("shared"), "<svg/>").unwrap();
    symlink("../shared", link).unwrap();
    let reply = client.request(request, "project_icon_response").await;
    assert_eq!(
        reply["icon"],
        json!({"mimeType":"image/svg+xml","data":"PHN2Zy8+"})
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn remove_archives_workspaces_and_preserves_files() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    std::fs::write(&marker, "keep").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({"owned_subscriptions":true})).await;
    let ws = client.directory(dir.path()).await;
    let id = &ws["projectId"];
    client.subscribe().await;
    assert_eq!(client.set_icon(id, upload(PNG)).await["accepted"], true);
    assert_eq!(client.event("project.update").await["kind"], "upsert");
    client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let removed = client.remove(id).await;
    assert_eq!(removed["accepted"], true, "{removed}");
    assert_eq!(removed["removedWorkspaceIds"], json!([ws["id"]]));
    let event = client.event("project.update").await;
    assert_eq!(event["kind"], "remove");
    assert_eq!(event["projectId"], *id);
    loop {
        let event = client.event("workspace_update").await;
        if event["kind"] == "remove" {
            assert_eq!(event["id"], ws["id"]);
            assert_eq!(event["removedProjectId"], *id);
            break;
        }
    }
    let listing = client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(listing["entries"], json!([]));
    assert_eq!(client.projects().await, json!([]));
    assert!(!icon_file(home.path(), id).exists());
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "keep");
    let missing = client.remove(id).await;
    assert_eq!(missing["accepted"], true, "{missing}");
    assert_eq!(missing["removedWorkspaceIds"], json!([]));
    assert_eq!(missing.get("error"), Some(&Value::Null));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn remove_preserves_clean_daemon_owned_worktree_and_registration() {
    fn git(path: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(path)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    git(root, &["init", "-b", "main"]);
    std::fs::write(root.join("marker"), "keep").unwrap();
    git(root, &["add", "marker"]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "root",
        ],
    );

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let reply = client
        .request(
            json!({"type":"workspace.create.request","source":{
                "kind":"worktree","cwd":root,"worktreeSlug":"preserved"
            }}),
            "workspace.create.response",
        )
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    let ws = &reply["workspace"];
    let path = Path::new(ws["workspaceDirectory"].as_str().unwrap());
    assert!(paseo_core::workspace_provisioning::has_paseo_worktree_metadata(path));
    assert!(git(path, &["status", "--porcelain"]).is_empty());
    let registrations = || git(root, &["worktree", "list", "--porcelain"]);
    let before = registrations();
    let entry = format!("worktree {}", path.canonicalize().unwrap().display());
    assert!(before.lines().any(|line| line == entry), "{before}");

    let removed = client.remove(&ws["projectId"]).await;
    assert_eq!(removed["accepted"], true, "{removed}");
    assert_eq!(removed["removedWorkspaceIds"], json!([ws["id"]]));
    assert_eq!(
        std::fs::read_to_string(path.join("marker")).unwrap(),
        "keep"
    );
    assert_eq!(registrations(), before);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_project_still_publishes_updates_and_removal() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, json!({})).await;
    let ws = client.directory(dir.path()).await;
    let id = &ws["projectId"];
    let archived = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":ws["id"]}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    client.subscribe().await;
    assert_eq!(client.rename(id, json!("Empty")).await["accepted"], true);
    assert_eq!(
        client.event("project.update").await["project"]["projectDisplayName"],
        "Empty"
    );
    let removed = client.remove(id).await;
    assert_eq!(removed["accepted"], true, "{removed}");
    assert_eq!(removed["removedWorkspaceIds"], json!([]));
    let event = client.event("project.update").await;
    assert_eq!(event["kind"], "remove");
    assert_eq!(event["projectId"], *id);
    assert_eq!(client.projects().await, json!([]));
    daemon.shutdown().await.unwrap();
}
