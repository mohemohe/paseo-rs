#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use workspace_rpc::{Client, start};

const UPDATE: &str = "fs.file.update";
const WAIT: Duration = Duration::from_secs(12);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn receive(ws: &mut Socket, kind: &str) -> Value {
    timeout(WAIT, async {
        loop {
            if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                let message = &frame["message"];
                assert_eq!(message["type"], kind, "{frame}");
                return message["payload"].clone();
            }
        }
    })
    .await
    .expect("file watch frame timed out")
}

async fn legacy_request(ws: &mut Socket, request: Value, response: &str) -> Value {
    ws.send(Message::text(
        json!({"type":"session","message":request}).to_string(),
    ))
    .await
    .unwrap();
    let payload = receive(ws, response).await;
    assert_eq!(payload["requestId"], request["requestId"]);
    assert_eq!(payload["subscriptionId"], request["subscriptionId"]);
    payload
}

#[tokio::test]
async fn missing_create_delete_and_legacy_unsubscribe() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("new.txt");
    let daemon = start(home.path()).await;
    let (mut ws, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    let hello = json!({"type":"hello","protocolVersion":1,"clientType":"cli","clientId":"legacy",
        "sessionPermissions":["workspace.read"]});
    ws.send(Message::text(hello.to_string())).await.unwrap();
    assert_eq!(receive(&mut ws, "status").await["status"], "server_info");
    let reply = legacy_request(
        &mut ws,
        json!({"type":"fs.file.subscribe.request","requestId":"watch",
        "subscriptionId":"mine","cwd":dir.path(),"path":"./new.txt"}),
        "fs.file.subscribe.response",
    )
    .await;
    assert_eq!(reply["initial"]["status"], "missing", "{reply}");
    assert_eq!(reply["initial"]["path"], "./new.txt");
    fs::write(&file, "created").unwrap();
    let update = receive(&mut ws, UPDATE).await;
    assert_eq!(update["subscriptionId"], "mine");
    assert_eq!(update["version"]["status"], "ready");
    assert_eq!(update["version"]["path"], "./new.txt");
    assert_eq!(update["version"]["size"], 7);
    fs::remove_file(&file).unwrap();
    let update = receive(&mut ws, UPDATE).await;
    assert_eq!(update["subscriptionId"], "mine");
    assert_eq!(update["version"]["status"], "missing");
    for id in ["stop", "again"] {
        legacy_request(
            &mut ws,
            json!({"type":"fs.file.unsubscribe.request","requestId":id,
            "subscriptionId":"mine"}),
            "fs.file.unsubscribe.response",
        )
        .await;
    }
    fs::write(file, "recreated").unwrap();
    assert!(
        timeout(Duration::from_millis(500), receive(&mut ws, UPDATE))
            .await
            .is_err()
    );
    drop(ws);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_target_retains_per_listener_paths_and_modern_release() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("item");
    fs::write(&file, format!("{}界", "a".repeat(8191))).unwrap();
    let daemon = start(home.path()).await;
    let mut first = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let mut second = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let mut ids = Vec::new();
    let mut revisions = Vec::new();
    for (client, cwd, requested, path) in [
        (&mut first, dir.path(), file.to_str().unwrap(), "sub/item"),
        (&mut second, sub.as_path(), "./item", "item"),
    ] {
        let reply = client
            .request(
                json!({"type":"fs.file.subscribe.request","cwd":cwd,"path":requested}),
                "fs.file.subscribe.response",
            )
            .await;
        assert!(client.events.iter().all(|e| e["type"] != UPDATE));
        let id = reply["subscriptionId"].as_str().unwrap();
        uuid::Uuid::parse_str(id).unwrap();
        ids.push(id.to_owned());
        let initial = &reply["initial"];
        assert_eq!(initial["status"], "ready", "{reply}");
        assert_eq!(initial["kind"], "text");
        assert_eq!(initial["cwd"], json!(cwd));
        assert_eq!(initial["path"], path);
        revisions.push(initial["revision"].as_str().unwrap().to_owned());
    }
    assert_ne!(ids[0], ids[1]);
    fs::write(&file, "modified").unwrap();
    for (i, client, cwd, path) in [
        (0, &mut first, dir.path(), "sub/item"),
        (1, &mut second, sub.as_path(), "item"),
    ] {
        let update = timeout(WAIT, client.event(UPDATE)).await.unwrap();
        assert_eq!(update["subscriptionId"], ids[i]);
        let version = &update["version"];
        assert_eq!(version["cwd"], json!(cwd));
        assert_eq!(version["path"], path);
        assert_eq!(version["status"], "ready");
        assert_eq!(version["size"], 8);
        assert_ne!(version["revision"].as_str().unwrap(), revisions[i]);
    }
    let released = first
        .request(
            json!({"type":"subscription.release.request","subscriptionId":ids[0]}),
            "subscription.release.response",
        )
        .await;
    assert_eq!(released["subscriptionId"], ids[0]);
    fs::write(file, "last").unwrap();
    let update = timeout(WAIT, second.event(UPDATE)).await.unwrap();
    assert_eq!(update["subscriptionId"], ids[1]);
    assert_eq!(update["version"]["size"], 4);
    assert!(
        timeout(Duration::from_millis(500), first.event(UPDATE))
            .await
            .is_err()
    );
    drop((first, second));
    daemon.shutdown().await.unwrap();
}
