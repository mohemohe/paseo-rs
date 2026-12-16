use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

async fn observe(client: &mut Client) -> String {
    let result = client
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let id = result["subscriptionId"].as_str().unwrap();
    uuid::Uuid::parse_str(id).unwrap();
    id.into()
}

async fn wait(client: &mut Client, sid: &str, id: &Value, status: &str) -> Value {
    timeout(Duration::from_secs(20), async {
        loop {
            let change = client.event("hosts.changed").await;
            assert_eq!(change["subscriptionId"], sid);
            if let Some(host) = change["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["registrationId"] == *id && row["status"] == status)
            {
                return host.clone();
            }
        }
    })
    .await
    .expect("host state change")
}

async fn add(client: &mut Client, address: String) -> Value {
    client
        .request(
            json!({"type":"hosts.add.request","input":{"connection":address}}),
            "hosts.add.response",
        )
        .await["host"]["registrationId"]
        .clone()
}

#[tokio::test]
async fn persistence_and_crud() {
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let b_home = tempfile::tempdir().unwrap();
    let b = start(b_home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;
    let address = b.local_addr().to_string();
    let id = add(&mut client, address.clone()).await;
    let online = wait(&mut client, &sid, &id, "online").await;
    let patch = json!({"type":"hosts.update.request","registrationId":id,"patch":{"label":"worker","metadata":{"key":"value"},"enabled":false}});
    let host = client.request(patch.clone(), "hosts.update.response").await["host"].clone();
    assert_eq!(host["status"], "disabled");
    assert_eq!(host["serverId"], online["serverId"]);
    assert!(host.get("connection").is_none());
    assert!(host.get("connectedAt").is_none());
    let file = home.path().join("hosts.json");
    let rows: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(rows[0]["connection"], address);
    assert_eq!(rows[0]["label"], "worker");
    assert_eq!(rows[0]["metadata"]["key"], "value");
    assert_eq!(rows[0]["source"]["id"], "owner");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    drop(client);
    a.shutdown().await.unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let list = client
        .request(json!({"type":"hosts.list.request"}), "hosts.list.response")
        .await;
    assert_eq!(list["directory"]["hosts"], json!([host]));
    let sid = observe(&mut client).await;
    client.request(json!({"type":"hosts.update.request","registrationId":id,"patch":{"enabled":true,"label":null}}),"hosts.update.response").await;
    assert!(wait(&mut client, &sid, &id, "online").await["label"].is_null());
    client
        .request(
            json!({"type":"subscription.release.request","subscriptionId":sid}),
            "subscription.release.response",
        )
        .await;
    client
        .request(
            json!({"type":"hosts.remove.request","registrationId":id}),
            "hosts.remove.response",
        )
        .await;
    assert_eq!(
        client.request(patch, "rpc_error").await["code"],
        "host_unknown"
    );
    assert!(
        client
            .events
            .iter()
            .all(|event| event["type"] != "hosts.changed")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap(),
        json!([])
    );
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn identity_and_disconnect() {
    let ah = tempfile::tempdir().unwrap();
    let bh = tempfile::tempdir().unwrap();
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let (mut client, info) = Client::connect_with_options(&a, None, true).await;
    let (_, other) = Client::connect_with_options(&b, None, true).await;
    let sid = observe(&mut client).await;
    let own = add(&mut client, a.local_addr().to_string()).await;
    let rejected = wait(&mut client, &sid, &own, "error").await;
    assert_eq!(rejected["serverId"], info["serverId"]);
    assert_eq!(rejected["error"]["code"], "self_host");
    assert!(rejected["nextRetryAt"].is_null());
    let id = add(&mut client, b.local_addr().to_string()).await;
    let online = wait(&mut client, &sid, &id, "online").await;
    assert_eq!(online["serverId"], other["serverId"]);
    assert!(online["version"].is_string());
    assert_eq!(online["permissions"], other["permissions"]);
    assert_eq!(online["connectedAt"], online["lastOnlineAt"]);
    assert!(online["connectedAt"].is_string());
    let duplicate = add(&mut client, b.local_addr().port().to_string()).await;
    assert_eq!(
        wait(&mut client, &sid, &duplicate, "error").await["error"]["code"],
        "duplicate_host"
    );
    b.shutdown().await.unwrap();
    let offline = wait(&mut client, &sid, &id, "offline").await;
    assert!(offline["nextRetryAt"].is_string());
    assert!(offline.get("version").is_none());
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn source_key_and_validation() {
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let mut request = json!({"type":"hosts.add.request","input":{"sourceKey":"test","connection":format!("ws://{}/ws?password=private",a.local_addr()),"metadata":{"b":"2","a":"1"}}});
    let host = client.request(request.clone(), "hosts.add.response").await["host"].clone();
    assert_eq!(
        host["targetDescription"],
        format!("ws://{}", a.local_addr())
    );
    assert!(!host.to_string().contains("private"));
    assert_eq!(
        client.request(request.clone(), "hosts.add.response").await["host"]["registrationId"],
        host["registrationId"]
    );
    request["input"]["connection"] = json!(a.local_addr().to_string());
    assert_eq!(
        client.request(request.clone(), "rpc_error").await["code"],
        "source_conflict"
    );
    request["input"]["connection"] = json!("ssh://x");
    assert_eq!(
        client.request(request, "rpc_error").await["code"],
        "invalid_connection"
    );
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn handshake_rejection_and_identity_pin() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&a, None, true).await;
    let sid = observe(&mut client).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let id = add(&mut client, format!("ws://{address}/ws?password=a%20b")).await;
    let handshake = async |response: Value| {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(
            hello["clientId"],
            format!(
                "host-link-{}-{}",
                info["serverId"].as_str().unwrap(),
                id.as_str().unwrap()
            )
        );
        assert_eq!(hello["hostLink"], true);
        assert_eq!(hello["clientInfo"]["appKind"], "daemon");
        assert_eq!(hello["capabilities"]["owned_subscriptions"], true);
        assert_eq!(hello["capabilities"]["explicit_event_subscriptions"], true);
        assert_eq!(hello["capabilities"]["binary_chunking_v1"], true);
        socket
            .send(Message::text(response.to_string()))
            .await
            .unwrap();
        hello
    };
    let hello = timeout(
        Duration::from_secs(10),
        handshake(json!({"type":"hello.rejected","reason":"incorrect_password"})),
    )
    .await
    .unwrap();
    assert_eq!(hello["auth"], json!({"kind":"password","password":"a b"}));
    let rejected = wait(&mut client, &sid, &id, "error").await;
    assert_eq!(rejected["error"]["code"], "authentication_failed");
    assert!(rejected["nextRetryAt"].is_null());
    let update = json!({"type":"hosts.update.request","registrationId":id,"patch":{"connection":address.to_string()}});
    for (server, status, code) in [
        ("first", "offline", "unsupported_capability"),
        ("second", "error", "server_id_mismatch"),
    ] {
        client
            .request(update.clone(), "hosts.update.response")
            .await;
        let response = json!({"type":"session","message":{"type":"status","payload":{"status":"server_info","serverId":server,"features":{"connectedHosts":true}}}});
        timeout(Duration::from_secs(10), handshake(response))
            .await
            .unwrap();
        let host = wait(&mut client, &sid, &id, status).await;
        assert_eq!(host["serverId"], "first");
        assert_eq!(host["error"]["code"], code);
        assert_eq!(host["nextRetryAt"].is_string(), status == "offline");
    }
    a.shutdown().await.unwrap();
}
