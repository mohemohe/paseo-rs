use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, future::Future, net::SocketAddr, time::Duration};
use tempfile::TempDir;
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
async fn bounded<T>(f: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), f).await.unwrap()
}

struct Fixture {
    home: TempDir,
    handle: DaemonHandle,
    client: ClientWebSocket,
}

async fn start_daemon(home: &TempDir) -> DaemonHandle {
    DaemonConfig {
        paseo_home: home.path().join(".paseo"),
        listen: "0".into(),
    }
    .start_with_skills_home(home.path().to_owned())
    .await
    .unwrap()
}

impl Fixture {
    async fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let handle = start_daemon(&home).await;
        let client = connect(handle.local_addr()).await;
        Self {
            home,
            handle,
            client,
        }
    }
    async fn rpc(&mut self, action: &str, mut request: Value) -> Value {
        request["type"] = json!(format!("agent.skills.{action}.request"));
        request["requestId"] = json!("test");
        bounded(self.client.send(Message::text(
            json!({"type":"session","message":request}).to_string(),
        )))
        .await
        .unwrap();
        loop {
            let response = next_session_message(&mut self.client).await;
            if response["payload"]["requestId"] == "test" {
                assert_eq!(
                    response["type"],
                    format!("agent.skills.{action}.response"),
                    "{response}"
                );
                return response["payload"].clone();
            }
        }
    }
    fn config(&self) -> Value {
        serde_json::from_slice(&fs::read(self.home.path().join(".paseo/config.json")).unwrap())
            .unwrap()
    }
}
async fn connect(addr: SocketAddr) -> ClientWebSocket {
    connect_named(addr, "skills-test").await
}

async fn connect_named(addr: SocketAddr, id: &str) -> ClientWebSocket {
    let (mut client, _) = bounded(connect_async(format!("ws://{addr}/ws")))
        .await
        .expect("websocket handshake");
    bounded(
        client.send(Message::text(
            json!({
                "type": "hello",
                "clientId": id,
                "clientType": "cli",
                "protocolVersion": 1,
                "capabilities": {"agent_active_turn_behaviors": true},
            })
            .to_string(),
        )),
    )
    .await
    .expect("hello");
    let status = next_session_message(&mut client).await;
    assert_eq!(status["type"], "status", "first frame: {status}");
    client
}

async fn next_session_message(client: &mut ClientWebSocket) -> Value {
    loop {
        let frame = bounded(client.next())
            .await
            .expect("websocket open")
            .expect("websocket read");
        if let Message::Text(text) = frame {
            let root: Value = serde_json::from_str(&text).expect("valid JSON");
            if root["type"] == "session" {
                return root["message"].clone();
            }
        }
    }
}

#[tokio::test]
async fn startup_repairs_drift_without_installing_absent_skills() {
    let mut f = Fixture::start().await;
    assert_eq!(
        f.rpc("get_status", json!({})).await["state"],
        "not-installed"
    );
    let file = f.home.path().join(".agents/skills/paseo/SKILL.md");
    assert!(!file.exists());
    f.rpc(
        "save_selection",
        json!({"selection":{"mode":"custom","skills":["paseo"]}}),
    )
    .await;
    let original = fs::read(&file).unwrap();
    drop(f.client);
    f.handle.shutdown().await.unwrap();

    fs::write(&file, "modified").unwrap();
    let unselected = f.home.path().join(".agents/skills/paseo-help");
    fs::create_dir(&unselected).unwrap();
    fs::write(unselected.join("extra"), "keep").unwrap();
    let handle = start_daemon(&f.home).await;
    bounded(async {
        while fs::read(&file).ok().as_ref() != Some(&original) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    handle.shutdown().await.unwrap();
    assert_eq!(fs::read(unselected.join("extra")).unwrap(), b"keep");
    assert!(!unselected.join("SKILL.md").exists());
}

#[tokio::test]
async fn lifecycle() {
    let mut f = Fixture::start().await;
    let home = f.home.path().to_owned();
    let initial = f.rpc("get_status", json!({})).await;
    assert_eq!(initial["state"], "not-installed");
    assert_eq!(initial["selection"], json!({"mode":"all"}));
    assert_eq!(
        initial["available"],
        json!([
            "paseo",
            "paseo-advisor",
            "paseo-committee",
            "paseo-handoff",
            "paseo-help",
            "paseo-plugin"
        ])
    );
    let installed = f.rpc("reconcile", json!({})).await;
    assert_eq!(installed["state"], "up-to-date");
    assert_eq!(installed["installed"], initial["available"]);
    let dir = home.join(".agents/skills/paseo");
    let file = dir.join("SKILL.md");
    let bytes = fs::read(&file).unwrap();
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let manifest = dir.join(".paseo-managed-files.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&manifest).unwrap()).unwrap(),
        json!({"version":1,"files":{"SKILL.md":hash}})
    );
    fs::write(dir.join("extra"), "keep").unwrap();
    assert_eq!(f.rpc("get_status", json!({})).await, installed);
    fs::write(&file, "modified").unwrap();
    fs::write(dir.join("obsolete"), &bytes).unwrap();
    fs::write(dir.join("edited"), "preserve").unwrap();
    fs::write(
        &manifest,
        json!({"version":1,"files":{"SKILL.md":hash,"obsolete":hash,"edited":hash}}).to_string(),
    )
    .unwrap();
    let drift = f.rpc("get_status", json!({})).await;
    assert_eq!(drift["state"], "drift");
    assert_eq!(drift["ops"], json!([{"kind":"update","name":"paseo"}]));
    assert_eq!(f.rpc("reconcile", json!({})).await, installed);
    assert_eq!(fs::read(file).unwrap(), bytes);
    assert!(!dir.join("obsolete").exists());
    assert_eq!(fs::read_to_string(dir.join("edited")).unwrap(), "preserve");
    assert_eq!(fs::read_to_string(dir.join("extra")).unwrap(), "keep");
    let selection = json!({"mode":"custom","skills":[" paseo ","paseo",""]});
    let mut pending = f
        .rpc(
            "save_selection",
            json!({"selection":selection,"confirmedRemovals":["paseo-help"]}),
        )
        .await;
    let removals = pending
        .as_object_mut()
        .unwrap()
        .remove("confirmationRequired")
        .unwrap()["removals"]
        .clone();
    assert_eq!(
        removals,
        json!([
            "paseo-advisor",
            "paseo-committee",
            "paseo-handoff",
            "paseo-help",
            "paseo-plugin"
        ])
    );
    assert_eq!(pending, installed);
    assert_eq!(f.rpc("get_status", json!({})).await, installed);
    let saved = f
        .rpc(
            "save_selection",
            json!({"selection":selection,"confirmedRemovals":removals}),
        )
        .await;
    assert_eq!(saved.get("confirmationRequired"), Some(&Value::Null));
    assert_eq!(saved["installed"], json!(["paseo"]));
    assert_eq!(
        saved["selection"],
        json!({"mode":"custom","skills":["paseo"]})
    );
    assert_eq!(
        f.config()["agents"]["skills"]["selection"],
        saved["selection"]
    );
    for root in [".agents/skills", ".claude/skills", ".gemini/config/skills"] {
        assert!(home.join(root).join("paseo/SKILL.md").exists());
        assert!(!home.join(root).join("paseo-help").exists());
    }
    let status = f.rpc("uninstall", json!({})).await;
    assert_eq!(status["state"], "not-installed");
    assert_eq!(status["installed"], json!([]));
    assert_eq!(status["selection"], saved["selection"]);
    assert!(!dir.exists());
    f.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_import_and_retirement() {
    let mut f = Fixture::start().await;
    let home = f.home.path().to_owned();
    let action = "import_legacy_selection";
    let imported = f
        .rpc(
            action,
            json!({"selection":{"mode":"custom","skills":["paseo-help"," paseo ","paseo-help"]}}),
        )
        .await;
    assert_eq!(imported["imported"], true);
    assert_eq!(
        imported["selection"],
        json!({"mode":"custom","skills":["paseo","paseo-help"]})
    );
    let ignored = f.rpc(action, json!({"selection":{"mode":"all"}})).await;
    assert_eq!(ignored["imported"], false);
    assert_eq!(ignored["selection"], imported["selection"]);
    assert!(!home.join(".agents").exists());
    let legacy = home.join(".codex/skills/paseo");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("SKILL.md"), "old").unwrap();
    fs::write(
        legacy.join(".paseo-managed-files.json"),
        json!({"version":1,"files":{"SKILL.md":format!("{:x}",Sha256::digest(b"old"))}})
            .to_string(),
    )
    .unwrap();
    let retired = home.join(".claude/skills/paseo-chat");
    fs::create_dir_all(&retired).unwrap();
    assert_eq!(
        f.rpc("get_status", json!({})).await["installed"],
        json!(["paseo", "paseo-chat"])
    );
    let status = f.rpc("reconcile", json!({})).await;
    assert!(!legacy.exists());
    assert!(retired.exists());
    assert_eq!(
        status["ops"],
        json!([{"kind":"delete","name":"paseo-chat"}])
    );
    f.rpc("uninstall", json!({})).await;
    assert!(!retired.exists());
    f.handle.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn aliased_codex_root_and_explicit_all() {
    let mut f = Fixture::start().await;
    let home = f.home.path().to_owned();
    fs::create_dir_all(home.join(".codex")).unwrap();
    std::os::unix::fs::symlink(home.join(".agents/skills"), home.join(".codex/skills")).unwrap();
    let saved = f
        .rpc("save_selection", json!({"selection":{"mode":"all"}}))
        .await;
    assert_eq!(saved["state"], "up-to-date");
    assert!(home.join(".agents/skills/paseo/SKILL.md").is_file());
    let ignored = f
        .rpc(
            "import_legacy_selection",
            json!({"selection":{"mode":"custom","skills":[]}}),
        )
        .await;
    assert_eq!(ignored["imported"], false);
    assert_eq!(ignored["selection"], json!({"mode":"all"}));
    assert_eq!(f.rpc("reconcile", json!({})).await["ops"], json!([]));
    f.handle.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn linked_skills_are_unmanaged() {
    let mut f = Fixture::start().await;
    let home = f.home.path().to_owned();
    let checkout = home.join("checkout");
    fs::create_dir(&checkout).unwrap();
    fs::write(checkout.join("SKILL.md"), "personal").unwrap();
    let roots = [
        ".agents/skills",
        ".claude/skills",
        ".gemini/config/skills",
        ".codex/skills",
    ];
    for root in roots {
        fs::create_dir_all(home.join(root)).unwrap();
        std::os::unix::fs::symlink(&checkout, home.join(root).join("paseo")).unwrap();
    }
    let plan = f.rpc("get_status", json!({})).await;
    assert_eq!(plan["installed"], json!([]));
    assert!(
        plan["ops"]
            .as_array()
            .unwrap()
            .iter()
            .all(|op| op["name"] != "paseo")
    );
    // A missing sibling still needs installation, without writing through the other roots.
    let sibling = home.join(".claude/skills/paseo");
    fs::remove_file(&sibling).unwrap();
    let status = f.rpc("reconcile", json!({})).await;
    assert_eq!(status["ops"], json!([]));
    assert!(sibling.join("SKILL.md").is_file());
    f.rpc("uninstall", json!({})).await;
    assert!(!sibling.exists());
    assert!(home.join(".agents/skills/paseo").is_symlink());
    assert_eq!(
        fs::read_to_string(checkout.join("SKILL.md")).unwrap(),
        "personal"
    );
    assert_eq!(fs::read_dir(checkout).unwrap().count(), 1);
    f.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_plugin_disable_and_skill_selection_both_persist() {
    let mut f = Fixture::start().await;
    let mut plugin = connect_named(f.handle.local_addr(), "plugin-test").await;
    let path = f.home.path().join(".paseo/config.json");
    let config = json!({
        "version": 1,
        "pluginsEnabled": false,
        "plugins": {"example": {
            "source": "directory", "path": f.home.path().join("example"), "enabled": true
        }}
    });
    fs::write(path, config.to_string()).unwrap();
    let selection = json!({"mode":"custom","skills":["paseo"]});
    let disable = async {
        plugin.send(Message::text(json!({
            "type": "session",
            "message": {
                "type": "plugin.disable.request", "requestId": "disable", "pluginId": "example"
            }
        }).to_string())).await.unwrap();
        loop {
            let response = next_session_message(&mut plugin).await;
            if response["payload"]["requestId"] == "disable" {
                assert_eq!(response["type"], "plugin.disable.response", "{response}");
                break;
            }
        }
    };
    bounded(async {
        tokio::join!(
            disable,
            f.rpc("save_selection", json!({"selection":selection}))
        );
    })
    .await;
    let saved = f.config();
    assert_eq!(saved["plugins"]["example"]["enabled"], false);
    assert_eq!(saved["agents"]["skills"]["selection"], selection);
    f.handle.shutdown().await.unwrap();
}
