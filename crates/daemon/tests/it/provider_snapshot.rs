//! Catalogue caching and per-connection projection over the daemon websocket.

use crate::{fake_claude, workspace_rpc as rpc};
use std::{fs, path::Path, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
const UPDATE: &str = "providers_snapshot_update";

async fn start(home: &Path, command: Value) -> DaemonHandle {
    let config = json!({"agents":{"providers":{"claude":{
        "command":command,
        "env":{"CLAUDE_CONFIG_DIR":home,"PASEO_FAKE_CLAUDE_RECORD_DIR":home}
    }}}});
    fs::write(home.join("config.json"), config.to_string()).unwrap();
    rpc::start(home).await
}

fn count(home: &Path, log: &str) -> usize {
    fs::read_to_string(home.join(log)).unwrap().lines().count()
}

async fn connect(daemon: &DaemonHandle, capabilities: Value) -> Socket {
    let (mut socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    let hello = json!({
        "type":"hello","protocolVersion":1,"clientType":"cli",
        "clientId":uuid::Uuid::new_v4().to_string(),
        "sessionPermissions":["daemon.read"],"capabilities":capabilities
    });
    socket.send(Message::text(hello.to_string())).await.unwrap();
    assert_eq!(
        receive(&mut socket, "status").await["status"],
        "server_info"
    );
    socket
}

async fn receive(socket: &mut Socket, kind: &str) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                let msg = &frame["message"];
                assert_ne!(msg["type"], "rpc_error", "{msg}");
                if msg["type"] == kind {
                    return msg["payload"].clone();
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
}

async fn snapshot(socket: &mut Socket, hash: Option<&Value>) -> Value {
    let mut request = json!({"type":"get_providers_snapshot_request","requestId":"get"});
    if let Some(hash) = hash {
        request["ifNoneMatch"] = hash.clone();
    }
    let frame = json!({"type":"session","message":request});
    socket.send(Message::text(frame.to_string())).await.unwrap();
    let payload = receive(socket, "get_providers_snapshot_response").await;
    assert_eq!(payload["requestId"], "get");
    assert!(payload["generatedAt"].is_string());
    assert!(payload.get("cwd").is_none());
    payload
}

#[tokio::test]
async fn concurrent_reads_share_a_probe_and_conditionals_follow_hello() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(
        dir.path(),
        json!([fake_claude::find().expect("fake Claude")]),
    )
    .await;
    let mut embedded = connect(&daemon, json!({"compact_provider_snapshots":true})).await;
    let mut references = connect(
        &daemon,
        json!({
            "compact_provider_snapshots":true,"provider_snapshot_references":true
        }),
    )
    .await;
    let (initial, other) = tokio::join!(
        snapshot(&mut embedded, None),
        snapshot(&mut references, None)
    );
    assert!(
        initial["compactSnapshot"]["entries"][0]["status"] == "loading"
            || other["compactSnapshot"]["entries"][0]["status"] == "loading"
    );
    if initial["compactSnapshot"]["entries"][0]["status"] == "loading" {
        let entry = &initial["compactSnapshot"]["entries"][0];
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["label"], "Claude");
        assert!(entry.get("models").is_none() && entry.get("fetchedAt").is_none());
        let update = receive(&mut embedded, UPDATE).await;
        assert_eq!(update["compactSnapshot"]["entries"][0]["status"], "ready");
    }
    if other["compactSnapshot"]["entries"][0]["status"] == "loading" {
        let update = receive(&mut references, UPDATE).await;
        assert!(update["fetchedAt"]["claude"].is_string());
    }
    let body = snapshot(&mut embedded, None).await;
    let refs = snapshot(&mut references, None).await;
    assert_eq!(body["entries"], json!([]));
    assert_eq!(body["compactSnapshot"]["entries"][0]["status"], "ready");
    assert_eq!(
        body["compactSnapshot"]["entries"][0]["modes"][0]["icon"],
        "ShieldCheck"
    );
    let mut modern = connect(&daemon, json!({"custom_mode_icons":true})).await;
    assert_eq!(
        snapshot(&mut modern, None).await["entries"][0]["modes"][0]["icon"],
        "ShieldEllipsis"
    );
    let fetched = &body["compactSnapshot"]["entries"][0]["fetchedAt"];
    assert!(fetched.is_string());
    assert!(body.get("fetchedAt").is_none());
    assert_eq!(refs["entries"], json!([]));
    assert_eq!(refs["fetchedAt"]["claude"], *fetched);
    assert_eq!(refs["compactSnapshot"]["entries"][0]["provider"], "claude");
    assert!(
        refs["compactSnapshot"]["entries"][0]
            .get("fetchedAt")
            .is_none()
    );
    assert_ne!(refs["snapshotHash"], body["snapshotHash"]);
    for (client, first) in [(&mut embedded, &body), (&mut references, &refs)] {
        let hash = &first["snapshotHash"];
        assert_eq!(hash.as_str().unwrap().len(), 43);
        let cached = snapshot(client, Some(hash)).await;
        assert_eq!(cached["entries"], json!([]));
        assert_eq!(cached["notModified"], true);
        assert_eq!(cached["snapshotHash"], *hash);
        assert_eq!(cached.get("fetchedAt"), first.get("fetchedAt"));
        assert!(cached.get("compactSnapshot").is_none());
    }
    let mut legacy = connect(&daemon, json!({})).await;
    let full = snapshot(&mut legacy, Some(&body["snapshotHash"])).await;
    assert_eq!(full["entries"][0]["fetchedAt"], *fetched);
    assert_eq!(full["entries"][0]["models"][0]["provider"], "claude");
    assert_eq!(full["entries"][0]["modes"][2]["icon"], "ShieldCheck");
    for field in [
        "snapshotHash",
        "compactSnapshot",
        "notModified",
        "fetchedAt",
    ] {
        assert!(full.get(field).is_none(), "{field}");
    }
    assert_eq!(count(dir.path(), "versions.log"), 1);
    assert_eq!(count(dir.path(), "internal/discoveries.log"), 1);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_features_fold_draft_values_and_availability_tracks_enablement() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let daemon = start(home, json!([fake_claude::find().expect("fake Claude")])).await;
    let mut client = rpc::Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let list = json!({"type":"list_available_providers_request"});
    let available = client
        .request(list.clone(), "list_available_providers_response")
        .await;
    assert!(available["fetchedAt"].is_string());
    assert!(available["error"].is_null());
    assert_eq!(available["providers"].as_array().unwrap().len(), 1);
    assert_eq!(available["providers"][0]["provider"], "claude");
    assert_eq!(available["providers"][0]["available"], true);
    assert!(available["providers"][0]["error"].is_null());
    assert!(!home.join("versions.log").exists());
    let mut draft = json!({"type":"list_provider_features_request","draftConfig":{
        "provider":"claude","cwd":home,"model":"claude-opus-5-5","featureValues":{"fast_mode":true}
    }});
    let features = client
        .request(draft.clone(), "list_provider_features_response")
        .await;
    assert_eq!(features["provider"], "claude");
    assert_eq!(features.get("error"), Some(&Value::Null));
    assert!(features["fetchedAt"].is_string());
    assert!(
        features["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "fast_mode" && f["value"] == true)
    );
    draft["draftConfig"]["provider"] = json!("codex");
    let unsupported = client
        .request(draft.clone(), "list_provider_features_response")
        .await;
    assert!(unsupported["error"].is_string());
    assert!(unsupported.get("features").is_none());
    let config = home.join("config.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["agents"]["providers"]["claude"]["enabled"] = json!(false);
    fs::write(config, settings.to_string()).unwrap();
    let disabled = client
        .request(list, "list_available_providers_response")
        .await;
    assert_eq!(disabled["providers"][0]["available"], false);
    draft["draftConfig"]["provider"] = json!("claude");
    let disabled = client
        .request(draft, "list_provider_features_response")
        .await;
    assert_eq!(disabled["error"], "Provider claude is disabled");
    assert!(disabled.get("features").is_none());
    daemon.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn refresh_reprobes_and_pushes_to_owned_and_implicit_recipients() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let wrapper = home.join("wrapper");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ "$2" = "--version" ]; then
    "$@" >/dev/null || exit 1
    cat "$CLAUDE_CONFIG_DIR/version"
else
    exec "$@"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let fake = fake_claude::find().expect("fake Claude");
    fs::write(home.join("version"), "2.1.219 (Claude Code)").unwrap();
    let daemon = start(home, json!([wrapper, fake])).await;
    let mut owned = rpc::Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    let mut refs = connect(
        &daemon,
        json!({
            "compact_provider_snapshots":true,"provider_snapshot_references":true
        }),
    )
    .await;
    let loading = snapshot(&mut refs, None).await;
    assert_eq!(
        loading["compactSnapshot"]["entries"][0]["status"],
        "loading"
    );
    receive(&mut refs, UPDATE).await;
    let old = snapshot(&mut refs, None).await;
    let has_opus = |entry: &Value| {
        entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "claude-opus-5-5")
    };
    assert!(!has_opus(&old["compactSnapshot"]["entries"][0]));
    let mut embedded = connect(&daemon, json!({"compact_provider_snapshots":true})).await;
    let workspace_b = home.join("b");
    let mut requester = rpc::Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let before = owned
        .request(
            json!({"type":"get_providers_snapshot_request","cwd":workspace_b}),
            "get_providers_snapshot_response",
        )
        .await;
    assert!(!has_opus(&before["entries"][0]));
    let sub = owned
        .request(
            json!({
                "type":"session.events.set_subscription.request","events":[UPDATE]
            }),
            "session.events.set_subscription.response",
        )
        .await;
    assert!(sub["subscriptionId"].is_string());
    fs::write(home.join("version"), "2.1.326 (Claude Code)").unwrap();
    for (providers, expected) in [(json!(["codex"]), 1), (json!([]), 2)] {
        let ack = requester
            .request(
                json!({
                    "type":"refresh_providers_snapshot_request","providers":providers,"cwd":home.join("a")
                }),
                "refresh_providers_snapshot_response",
            )
            .await;
        assert_eq!(ack["acknowledged"], true);
        assert_eq!(count(home, "versions.log"), expected);
        assert_eq!(count(home, "internal/discoveries.log"), expected);
    }
    let full = owned.event(UPDATE).await;
    assert_eq!(full["subscriptionId"], sub["subscriptionId"]);
    assert!(has_opus(&full["entries"][0]));
    assert!(full.get("snapshotHash").is_none());
    assert!(full.get("cwd").is_none());
    assert_eq!(full["entries"][0]["modes"][0]["icon"], "ShieldCheck");
    let mut targets = Vec::new();
    for _ in 0..2 {
        let push = owned.event(UPDATE).await;
        assert_eq!(push["subscriptionId"], sub["subscriptionId"]);
        assert!(has_opus(&push["entries"][0]));
        targets.push(push["cwd"].clone());
    }
    assert!(targets.contains(&json!(workspace_b)));
    assert!(targets.contains(&json!(home.join("a"))));
    let update = receive(&mut refs, UPDATE).await;
    assert!(update.get("subscriptionId").is_none());
    assert!(update.get("compactSnapshot").is_none());
    assert_eq!(update["entries"], json!([]));
    assert_ne!(update["snapshotHash"], old["snapshotHash"]);
    assert_eq!(
        update["fetchedAt"]["claude"],
        full["entries"][0]["fetchedAt"]
    );
    let refreshed = snapshot(&mut refs, Some(&old["snapshotHash"])).await;
    assert_eq!(refreshed["snapshotHash"], update["snapshotHash"]);
    assert!(has_opus(&refreshed["compactSnapshot"]["entries"][0]));
    let embedded_update = receive(&mut embedded, UPDATE).await;
    assert_eq!(embedded_update["entries"], json!([]));
    assert_eq!(
        embedded_update["compactSnapshot"]["entries"][0]["modes"][1]["icon"],
        "ShieldCheck"
    );
    assert!(has_opus(&embedded_update["compactSnapshot"]["entries"][0]));
    assert_eq!(
        embedded_update["compactSnapshot"]["entries"][0]["fetchedAt"],
        full["entries"][0]["fetchedAt"]
    );
    assert_eq!(count(home, "versions.log"), 2);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_refresh_announces_without_a_get() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let daemon = start(home, json!([fake_claude::find().expect("fake Claude")])).await;
    let mut client = rpc::Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    let sub = client
        .request(
            json!({"type":"session.events.set_subscription.request","events":[UPDATE]}),
            "session.events.set_subscription.response",
        )
        .await;
    client
        .request(
            json!({"type":"refresh_providers_snapshot_request","cwd":home}),
            "refresh_providers_snapshot_response",
        )
        .await;
    let push = client.event(UPDATE).await;
    assert_eq!(push["subscriptionId"], sub["subscriptionId"]);
    assert_eq!(push["entries"][0]["status"], "ready");
    assert_eq!(push["cwd"], json!(home));
    assert_eq!(count(home, "versions.log"), 1);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_refresh_and_config_changes_rebuild_both_targets() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let daemon = start(home, json!([fake_claude::find().expect("fake Claude")])).await;
    let mut client = rpc::Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let global = json!({"type":"get_providers_snapshot_request"});
    let local = json!({"type":"get_providers_snapshot_request","cwd":home});
    let response = "get_providers_snapshot_response";
    let mut observer = connect(&daemon, json!({})).await;
    let initial = client.request(global.clone(), response).await;
    assert_eq!(initial["entries"][0]["status"], "loading");
    let before = receive(&mut observer, UPDATE).await;
    assert_eq!(before["entries"][0]["status"], "ready");
    let workspace = client.request(local.clone(), response).await;
    assert_eq!(count(home, "versions.log"), 1);
    client
        .request(
            json!({"type":"refresh_providers_snapshot_request","cwd":home,"providers":["claude"]}),
            "refresh_providers_snapshot_response",
        )
        .await;
    assert_eq!(count(home, "versions.log"), 2);
    assert_ne!(
        client.request(global.clone(), response).await["entries"][0]["fetchedAt"],
        before["entries"][0]["fetchedAt"]
    );
    assert_ne!(
        client.request(local.clone(), response).await["entries"][0]["fetchedAt"],
        workspace["entries"][0]["fetchedAt"]
    );

    let config = home.join("config.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["agents"]["providers"]["claude"]["label"] = json!("Local Claude");
    fs::write(config, settings.to_string()).unwrap();
    let mut observer = connect(&daemon, json!({})).await;
    let mut admin = rpc::Client::connect(&daemon, None).await;
    admin
        .request(
            json!({"type":"daemon.config.reload.request"}),
            "daemon.config.reload.response",
        )
        .await;
    for status in ["loading", "ready"] {
        let mut targets = Vec::new();
        for _ in 0..2 {
            let update = receive(&mut observer, UPDATE).await;
            assert_eq!(update["entries"][0]["label"], "Local Claude");
            assert_eq!(update["entries"][0]["status"], status);
            targets.push(update["cwd"].clone());
        }
        assert!(targets.contains(&Value::Null));
        assert!(targets.contains(&json!(home)));
    }
    let result = client.request(global, response).await;
    assert_eq!(result["entries"][0]["label"], "Local Claude");
    let result = client.request(local, response).await;
    assert_eq!(result["entries"][0]["label"], "Local Claude");
    assert_eq!(count(home, "versions.log"), 3);
    assert_eq!(count(home, "internal/discoveries.log"), 3);
    daemon.shutdown().await.unwrap();
}
