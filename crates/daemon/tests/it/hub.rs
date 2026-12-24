//! The relationship of a daemon with a Paseo Hub.
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::fake_hub::FakeHub;
use crate::workspace_rpc::{Client, start};

const CONNECT: &str = "hub.management.daemon.connect";
const STATUS: &str = "hub.management.daemon.get_status";
const DISCONNECT: &str = "hub.management.daemon.disconnect";
const UPDATE: &str = "hub.management.daemon.permissions.update";

async fn ask(client: &mut Client, kind: &str, mut message: Value) -> Value {
    message["type"] = json!(format!("{kind}.request"));
    client.request(message, &format!("{kind}.response")).await
}

async fn refused(client: &mut Client, kind: &str, mut message: Value) -> Value {
    message["type"] = json!(format!("{kind}.request"));
    client.request(message, "rpc_error").await
}

/// The status once the relationship is in `state`.
async fn until(client: &mut Client, state: &str) -> Value {
    for _ in 0..600 {
        let status = ask(client, STATUS, json!({})).await["status"].clone();
        if status["state"] == state {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the relationship is never {state}");
}

fn to(hub: &FakeHub, permissions: &[&str]) -> Value {
    json!({"hubUrl": format!("{}/", hub.origin()), "token": "enroll me",
        "permissions": permissions})
}

fn saved(home: &Path) -> Option<Value> {
    let text = std::fs::read(home.join("hub-relationship.json")).ok()?;
    Some(serde_json::from_slice(&text).unwrap())
}

async fn hello(
    socket: tokio_tungstenite::WebSocketStream<TcpStream>,
) -> (Client<TcpStream>, Value) {
    Client::hello(socket, "the hub".to_owned(), None, None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_gets_the_permissions_of_the_relationship_until_it_ends() {
    let mut hub = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let before = ask(&mut owner, STATUS, json!({})).await["status"].clone();
    let none = json!({"state":"not_connected","daemonId":null,"hubOrigin":null,"permissions":[],
        "connectedAt":null,"lastError":null});
    assert_eq!(before, none);

    let status = ask(&mut owner, CONNECT, to(&hub, &["hub.execute"])).await["status"].clone();
    assert_eq!(status["hubOrigin"], hub.origin());
    assert_eq!(status["permissions"], json!(["hub.execute"]));
    let id = status["daemonId"].as_str().unwrap().to_owned();
    let enrolled = hub.request().await;
    assert_eq!(enrolled["authorization"], "Bearer enroll me");
    let body = &enrolled["body"];
    assert_eq!(body["daemonId"], *id);
    assert_eq!(body["permissions"], json!(["hub.execute"]));
    assert!(
        body["daemonPublicKey"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    let secret = saved(home.path()).unwrap()["credential"]["secret"].clone();
    let secret = format!("Bearer {}", secret.as_str().unwrap());
    assert!(!enrolled.to_string().contains(&secret[7..]));

    let opened = hub.socket().await;
    assert_eq!(
        (opened.authorization, &opened.daemon_id),
        (secret.clone(), &id)
    );
    let (mut session, info) = hello(opened.socket).await;
    assert_eq!(info["permissions"], json!(["hub.execute"]));
    for feature in ["hubRelationship", "hubAgentRpc", "agentRequestReceipts"] {
        assert_eq!(info["features"][feature], true, "{feature}");
    }
    assert!(until(&mut owner, "connected").await["connectedAt"].is_string());
    let agents = json!({"type":"fetch_agents_request"});
    session.request(agents, "fetch_agents_response").await;
    for denied in [STATUS, UPDATE] {
        let denied = json!({"type": format!("{denied}.request")});
        let denied = session.request(denied, "rpc_error").await;
        assert_eq!(denied["code"], "access_denied", "{denied}");
    }
    let clients = json!({"type":"daemon.clients.list.request", "includeInternal": true});
    let clients = owner.request(clients, "daemon.clients.list.response").await;
    let mut clients = clients["sessions"].as_array().unwrap().iter();
    let shown = clients.find(|client| client["transport"] == "hub").unwrap();
    assert_eq!(shown["authMethod"], "hub", "{shown}");
    let again = refused(&mut owner, CONNECT, to(&hub, &[])).await;
    assert_eq!(again["error"], "This daemon already has a Hub relationship");

    let update = json!({"grant": ["daemon.read"], "revoke": ["hub.execute"]});
    let status = ask(&mut owner, UPDATE, update).await["status"].clone();
    assert_eq!(status["permissions"], json!(["daemon.read"]));
    let updated = hub.request().await;
    assert_eq!(updated["method"], "PATCH");
    assert_eq!(updated["path"], format!("/api/daemons/{id}"));
    assert_eq!(updated["authorization"], *secret);
    let info = session.event("status").await;
    assert_eq!(info["permissions"], json!(["daemon.read"]), "{info}");

    let gone = ask(&mut owner, DISCONNECT, json!({})).await;
    assert_eq!(gone["status"], none);
    assert!(gone.get("warning").is_none(), "{gone}");
    assert_eq!(hub.request().await["method"], "DELETE");
    assert_eq!(saved(home.path()), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_grants_a_hub_more_than_they_have() {
    let hub = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let tunnels = json!(["tunnel.manage", "workspace.read"]);
    let mut client = Client::connect(&daemon, Some(tunnels)).await;
    let wanted = to(&hub, &["workspace.read", "hub.execute"]);
    let denied = refused(&mut client, CONNECT, wanted).await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(
        denied["error"],
        "Caller lacks permission to grant: hub.execute"
    );
    let url = json!({"hubUrl": "ftp://hub.example", "token": "t"});
    let invalid = refused(&mut client, CONNECT, url).await;
    assert_eq!(invalid["code"], "handler_error");
    assert_eq!(saved(home.path()), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_daemon_connects_again_until_the_hub_revokes_it() {
    let mut hub = FakeHub::start().await;
    hub.answers().introduces_itself = false;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    ask(&mut owner, CONNECT, to(&hub, &["hub.execute"])).await;
    let mut opened = hub.socket().await;
    // The daemon speaks first to a Hub that does not say hello.
    use futures_util::StreamExt as _;
    let info = opened.socket.next().await.unwrap().unwrap().into_text();
    assert!(info.unwrap().contains("server_info"));
    drop(opened);
    // A lost connection comes back.
    hub.socket().await;
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let mut opened = hub.socket().await;
    until(&mut owner, "connected").await;
    hub.answers().connect = 503;
    let frame = |reason: &'static str| tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: 4403.into(),
        reason: reason.into(),
    };
    let mismatch = "daemon session permissions do not match enrollment";
    opened.socket.close(Some(frame(mismatch))).await.unwrap();
    let status = until(&mut owner, "reconnecting").await;
    let told = status["lastError"].as_str().unwrap();
    assert!(told.contains("hub permissions grant"), "{told}");
    hub.answers().connect = 401;
    let status = until(&mut owner, "revoked").await;
    assert_eq!(
        status["lastError"],
        "Hub rejected socket authentication (401)"
    );
    let record = saved(home.path()).unwrap();
    assert_eq!(record["state"], "revoked");
    assert_eq!(record.get("credential"), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enrollment_is_tried_again_unless_the_hub_rejects_it() {
    let mut hub = FakeHub::start().await;
    hub.answers().enroll = 500;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let status = ask(&mut owner, CONNECT, to(&hub, &[])).await["status"].clone();
    assert_eq!(status["state"], "reconnecting");
    assert_eq!(status["lastError"], "Hub enrollment failed (500)");
    let elsewhere = json!({"hubUrl": "https://hub.example", "token": "t"});
    let elsewhere = refused(&mut owner, CONNECT, elsewhere).await;
    assert_eq!(
        elsewhere["error"],
        "A pending Hub enrollment already exists for a different Hub"
    );
    let first = hub.request().await;
    hub.answers().enroll = 201;
    let second = hub.request().await;
    assert_eq!(first["body"], second["body"]);
    let _opened = hub.socket().await;
    until(&mut owner, "connected").await;

    hub.answers().revoke = 500;
    let gone = ask(&mut owner, DISCONNECT, json!({})).await;
    assert_eq!(gone["status"]["state"], "not_connected");
    let warning = gone["warning"].as_str().unwrap();
    assert!(warning.contains("may remain pending"), "{warning}");
    hub.answers().enroll = 403;
    let rejected = refused(&mut owner, CONNECT, to(&hub, &[])).await;
    assert_eq!(rejected["error"], "Hub enrollment failed (403)");
    assert_eq!(saved(home.path()), None);
    until(&mut owner, "not_connected").await;
    daemon.shutdown().await.unwrap();
}
