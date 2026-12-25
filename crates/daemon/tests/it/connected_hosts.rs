// client_tls also loads this fixture in its own private module.
mod tls_proxy {
    include!("../../../client/tests/support/tls_proxy.rs");
}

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
async fn trusted_tls_forwards_with_password() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hash = paseo_core::auth::bcrypt_hash("private", 4).unwrap();
    std::fs::write(
        bh.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    let b = super::transport::start_test_daemon(&bh).await;
    let proxy = tls_proxy::TlsProxy::start(b.local_addr(), &["localhost"]).await;
    let a = paseo_daemon::start_daemon_with_options(
        super::transport::daemon_config(&ah),
        paseo_daemon::DaemonLaunchOptions {
            connected_hosts_tls_config: Some(
                paseo_core::tls::client_config_with_roots(proxy.roots()).unwrap(),
            ),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (mut client, _) = Client::connect_with_options(&a, None, true).await;
    let sid = observe(&mut client).await;
    let origin = format!("wss://localhost:{}", proxy.addr().port());
    let id = add(&mut client, format!("{origin}?password=private")).await;
    let online = wait(&mut client, &sid, &id, "online").await;
    assert_eq!(online["targetDescription"], origin);
    let route = open(&mut client, &online["serverId"], "tls").await;
    assert_eq!(
        handshake(&mut client, &route).await["serverId"],
        online["serverId"]
    );
    rpc(&mut client, &route, json!({"type":"ping"}), "pong").await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_target_connects_and_routes() {
    let ah = tempfile::tempdir_in("/tmp").unwrap();
    let bh = tempfile::tempdir_in("/tmp").unwrap();
    let a = start(ah.path()).await;
    let socket = ah.path().join("b.sock");
    let (mut config, integrations) = crate::workspace_rpc::offline(bh.path());
    config.listen = format!("unix://{}", socket.display());
    let b = paseo_daemon::start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;
    let connection = format!("unix://{}", socket.display());
    let id = add(&mut client, connection.clone()).await;
    let online = wait(&mut client, &sid, &id, "online").await;
    assert_eq!(online["targetDescription"], connection);
    let route = open(&mut client, &online["serverId"], "unix").await;
    assert_eq!(
        handshake(&mut client, &route).await["status"],
        "server_info"
    );
    rpc(&mut client, &route, json!({"type":"ping"}), "pong").await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bare_unix_socket_path_target_connects() {
    let ah = tempfile::tempdir_in("/tmp").unwrap();
    let bh = tempfile::tempdir_in("/tmp").unwrap();
    let a = start(ah.path()).await;
    let socket = ah.path().join("c.sock");
    let (mut config, integrations) = crate::workspace_rpc::offline(bh.path());
    config.listen = format!("unix://{}", socket.display());
    let b = paseo_daemon::start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;
    let id = add(&mut client, socket.display().to_string()).await;
    let online = wait(&mut client, &sid, &id, "online").await;
    assert_eq!(
        online["targetDescription"],
        format!("unix://{}", socket.display())
    );
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn untrusted_tls_stays_offline_and_retries() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let proxy = tls_proxy::TlsProxy::start(b.local_addr(), &["localhost"]).await;
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;
    let id = add(
        &mut client,
        format!("wss://localhost:{}", proxy.addr().port()),
    )
    .await;
    let host = wait(&mut client, &sid, &id, "offline").await;
    assert!(host["lastOnlineAt"].is_null());
    assert_eq!(host["error"]["code"], "host_offline");
    assert!(
        host["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UnknownIssuer"),
        "{host}"
    );
    assert!(host["nextRetryAt"].is_string());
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
    request["input"]["connection"] = json!("ssh://-bad");
    assert_eq!(
        client.request(request, "rpc_error").await["code"],
        "invalid_connection"
    );
    a.shutdown().await.unwrap();
}

#[cfg(not(windows))]
#[tokio::test]
async fn pipe_targets_are_rejected_on_add_outside_windows() {
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    for connection in ["pipe://paseo", r"\\.\pipe\paseo"] {
        let rejected = client
            .request(
                json!({"type":"hosts.add.request","input":{"connection":connection}}),
                "rpc_error",
            )
            .await;
        assert_eq!(rejected["code"], "invalid_connection", "{connection}");
        assert_eq!(
            rejected["error"], "Windows named pipe targets are not supported on this platform.",
            "{connection}"
        );
    }
    let listed = client
        .request(json!({"type":"hosts.list.request"}), "hosts.list.response")
        .await;
    assert!(listed["directory"]["hosts"].as_array().unwrap().is_empty());
    a.shutdown().await.unwrap();
}

#[cfg(not(windows))]
#[tokio::test]
async fn pipe_targets_are_rejected_on_update_outside_windows() {
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let connection = format!("ws://{}/ws", a.local_addr());
    let id = add(&mut client, connection.clone()).await;
    for pipe in ["pipe://paseo", r"\\.\pipe\paseo"] {
        let rejected = client
            .request(
                json!({"type":"hosts.update.request","registrationId":id,"patch":{"connection":pipe}}),
                "rpc_error",
            )
            .await;
        assert_eq!(rejected["code"], "invalid_connection", "{pipe}");
        assert_eq!(
            rejected["error"], "Windows named pipe targets are not supported on this platform.",
            "{pipe}"
        );
    }
    let rows: Value =
        serde_json::from_slice(&std::fs::read(home.path().join("hosts.json")).unwrap()).unwrap();
    assert_eq!(rows[0]["connection"], connection);
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn tcp_password_and_authentication_close() {
    use futures_util::StreamExt;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            handshake::server::{Request, Response},
            protocol::CloseFrame,
        },
    };

    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let id = add(&mut client, format!("tcp://{address}?password=private")).await;
    timeout(Duration::from_secs(10), async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_hdr_async(stream, |request: &Request, mut response: Response| {
            assert_eq!(request.headers()["Authorization"], "Bearer private");
            let protocol = &request.headers()["Sec-WebSocket-Protocol"];
            assert_eq!(protocol, "paseo.bearer.private");
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", protocol.clone());
            Ok(response)
        })
        .await
        .unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(
            hello["auth"],
            json!({"kind":"password","password":"private"})
        );
        socket
            .close(Some(CloseFrame {
                code: 4401.into(),
                reason: "private".into(),
            }))
            .await
            .unwrap();
    })
    .await
    .unwrap();
    let rejected = wait(&mut client, &sid, &id, "error").await;
    assert_eq!(rejected["targetDescription"], format!("tcp://{address}"));
    assert!(!rejected.to_string().contains("private"));
    assert_eq!(rejected["error"]["code"], "authentication_failed");
    assert_eq!(
        rejected["error"]["message"],
        "Host rejected the credentials. Replace the connection credentials."
    );
    assert!(rejected["nextRetryAt"].is_null());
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
        assert!(hello["capabilities"].get("binary_chunking_v1").is_none());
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

#[tokio::test]
async fn wire_hello_verification_and_forwarding_acks() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

    async fn read(ws: &mut WebSocketStream<tokio::net::TcpStream>) -> Value {
        let frame = timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }
    let home = tempfile::tempdir().unwrap();
    let a = start(home.path()).await;
    let (mut client, manager) = Client::connect_with_options(&a, None, true).await;
    let sid = observe(&mut client).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let id = add(&mut client, listener.local_addr().unwrap().to_string()).await;
    let (stream, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut ws = accept_async(stream).await.unwrap();
    assert_eq!(read(&mut ws).await["hostLink"], true);
    let info = json!({"type":"session","message":{"type":"status","payload":{"status":"server_info","serverId":"pinned","features":{"connectedHosts":true,"hostMultiplexing":true}}}});
    ws.send(Message::text(info.to_string())).await.unwrap();
    wait(&mut client, &sid, &id, "online").await;
    // Cancel an open by scope before the destination has assigned a route ID.
    client.send_session(json!({"type":"hosts.route.open.request","requestId":"opening","serverId":"pinned","scopeId":"cancel"})).await;
    let opening = read(&mut ws).await;
    client
        .send_session(json!({"type":"hosts.route.close.request","scopeId":"cancel"}))
        .await;
    assert_eq!(
        read(&mut ws).await["message"],
        json!({"type":"hosts.route.close.request","scopeId":opening["message"]["channelId"]})
    );
    let frame = |data: &Value| {
        Message::text(json!({"type":"session","message":{"type":"hosts.route.frame","payload":{"subscriptionId":"link-id","binary":false,"data":data.to_string()}}}).to_string())
    };
    for mismatch in [true, false] {
        let server = json!("pinned");
        let (route, ()) = tokio::join!(open(&mut client, &server, "wire"), async {
            let request = read(&mut ws).await;
            let message = &request["message"];
            assert_eq!(message["type"], "hosts.link.open.request");
            assert_eq!(message["flowControl"], true);
            uuid::Uuid::parse_str(message["channelId"].as_str().unwrap()).unwrap();
            ws.send(Message::text(json!({"type":"session","message":{"type":"hosts.link.open.response","payload":{"requestId":message["requestId"],"routeId":"link-id","flowControl":true}}}).to_string())).await.unwrap();
        });
        send(&mut client, &route, hello()).await;
        let forwarded = read(&mut ws).await;
        assert_eq!(forwarded["message"]["routeId"], "link-id");
        let rewritten: Value =
            serde_json::from_str(forwarded["message"]["data"].as_str().unwrap()).unwrap();
        let digest = rewritten["clientId"]
            .as_str()
            .unwrap()
            .strip_prefix("route-")
            .unwrap();
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(rewritten.get("auth").is_none());
        assert_eq!(rewritten["routed"], true);
        assert_eq!(
            rewritten["producer"],
            json!({"serverId":manager["serverId"],"sourceId":"owner"})
        );
        assert_eq!(rewritten["sessionPermissions"], manager["permissions"]);
        assert_eq!(rewritten["capabilities"], hello()["capabilities"]);
        if mismatch {
            let mut bad = info.clone();
            bad["message"]["payload"]["serverId"] = json!("changed");
            ws.send(frame(&bad)).await.unwrap();
            assert_eq!(
                client.event("hosts.route.closed").await["code"],
                "server_id_mismatch"
            );
            assert_eq!(read(&mut ws).await["message"]["routeId"], "link-id");
            continue;
        }
        ws.send(frame(
            &json!({"type":"session","message":{"type":"status","payload":{"status":"starting"}}}),
        ))
        .await
        .unwrap();
        ws.send(frame(&info)).await.unwrap();
        assert_eq!(inner(&mut client, &route).await, info["message"]);
        let binary = paseo_protocol::encode_host_route_frame("link-id", &[1, 0, 255]).unwrap();
        ws.send(Message::binary(binary)).await.unwrap();
        assert_eq!(
            client.binary().await,
            paseo_protocol::encode_host_route_frame(&route, &[1, 0, 255]).unwrap()
        );
        for sequence in 1..=3 {
            assert_eq!(
                read(&mut ws).await["message"],
                json!({"type":"hosts.link.ack.request","routeId":"link-id","sequence":sequence})
            );
        }
    }
    // Flush replies and EOF together. Read directly because event() buffers
    // unrelated events and would hide a premature route closure.
    for id in 1..=3 {
        ws.feed(frame(&json!({"type":"session","message":{"type":"daemon.update.response","payload":{"requestId":id.to_string()}}}))).await.unwrap();
    }
    ws.close(None).await.unwrap();
    for id in 1..=3 {
        loop {
            let message = client.next().await;
            if message["type"] == "hosts.route.frame" {
                let reply: Value =
                    serde_json::from_str(message["payload"]["data"].as_str().unwrap()).unwrap();
                assert_eq!(reply["message"]["payload"]["requestId"], id.to_string());
                break;
            }
            assert_ne!(message["type"], "hosts.route.closed");
        }
    }
    let closed = client.event("hosts.route.closed").await;
    assert_eq!(closed["message"], "Host pinned disconnected");
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn physical_link_ceiling_source_encoding_and_virtual_close() {
    let home = tempfile::tempdir().unwrap();
    let b = start(home.path()).await;
    let mut link = Client::connect(&b, Some(json!(["daemon.read"]))).await;
    let mut observer = Client::connect(&b, None).await;
    let request = json!({"type":"hosts.link.open.request","channelId":"direct","flowControl":true});
    let opened = link
        .request(request.clone(), "hosts.link.open.response")
        .await;
    assert_eq!(opened["flowControl"], true);
    let id = opened["routeId"].as_str().unwrap();
    let mut message = hello();
    message["sessionPermissions"] = json!(["daemon.read", "tunnel.manage"]);
    message["producer"] = json!({"serverId":"one:two","sourceId":"日 /+!"});
    send(&mut link, id, message).await;
    let info = inner(&mut link, id).await;
    assert_eq!(
        info["payload"]["sourceId"],
        "route:owner:one%3Atwo:%E6%97%A5%20%2F%2B!"
    );
    assert_eq!(info["payload"]["permissions"], json!(["daemon.read"]));
    link.send_session(json!({"type":"hosts.link.ack.request","routeId":id,"sequence":1}))
        .await;
    let second = link.request(request, "hosts.link.open.response").await;
    let other = second["routeId"].as_str().unwrap();
    send(&mut link, other, json!({"type":"ping"})).await;
    assert_eq!(
        link.event("hosts.route.closed").await,
        json!({"subscriptionId":other,"code":"permission_denied","message":"Invalid hello"})
    );
    clients(&mut observer, 3).await;
    drop(link);
    clients(&mut observer, 1).await;
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn routed_binary_upload_and_plugin_response() {
    use paseo_protocol::{
        FileBeginMetadata, FileTransferEncoding, decode_host_route_frame, encode_file_begin,
        encode_file_chunk, encode_file_end, encode_host_route_frame,
    };
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(
        bh.path().join("config.json"),
        r#"{"version":1,"pluginsEnabled":true}"#,
    )
    .unwrap();
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut client = Client::connect(&a, None).await;
    let mut admin = Client::connect(&b, None).await;
    let fixture = crate::test_paths::manifest_dir().join("tests/fixtures/subscriptions");
    admin
        .request(
            json!({"type":"plugin.directory.install.request","path":fixture}),
            "plugin.directory.install.response",
        )
        .await;
    let server = connect_host(&mut client, &b).await;
    let route = open(&mut client, &server, "bytes").await;
    handshake(&mut client, &route).await;
    let bytes = [0u8, 255, 48, 0, 1, 8];
    let modified = "2026-01-01T00:00:00.000Z";
    let mime = "application/octet-stream";
    send(
        &mut client,
        &route,
        json!({"type":"session","message":{"type":"file.upload.request","requestId":"in",
        "fileName":"bytes.bin","mimeType":mime,"size":bytes.len(),"modifiedAt":modified}}),
    )
    .await;
    let metadata = FileBeginMetadata {
        mime: mime.into(),
        size: bytes.len() as u64,
        encoding: FileTransferEncoding::Binary,
        modified_at: modified.into(),
        revision: None,
        file_name: Some("bytes.bin".into()),
    };
    for frame in [
        encode_file_begin("in", &metadata).unwrap(),
        encode_file_chunk("in", &bytes).unwrap(),
        encode_file_end("in").unwrap(),
    ] {
        client
            .send_binary(encode_host_route_frame(&route, &frame).unwrap())
            .await;
    }
    let result = inner(&mut client, &route).await;
    assert_eq!(result["type"], "file.upload.response", "{result}");
    assert_eq!(result["payload"]["requestId"], "in");
    let path = std::path::Path::new(result["payload"]["file"]["path"].as_str().unwrap());
    assert!(path.starts_with(bh.path()));
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    send(&mut client,&route,json!({"type":"session","message":{"type":"plugin.rpc.invoke.request","requestId":"out","pluginId":"subscriptions","method":"bytes","input":{}}})).await;
    let frame = client.binary().await;
    let (id, data) = decode_host_route_frame(&frame).unwrap();
    assert_eq!(id, route);
    assert_eq!(data, [0x21, 3, b'o', b'u', b't', 0, 255]);

    // The client adapter must preserve both directions of the binary protocol.
    let mut routed = routed_client(&a, server.as_str().unwrap()).await.unwrap();
    let file = routed
        .upload_file("bytes.bin", mime, &bytes, Some(modified))
        .await
        .unwrap();
    assert!(std::path::Path::new(&file.path).starts_with(bh.path()));
    assert_eq!(std::fs::read(file.path).unwrap(), bytes);
    assert_eq!(
        routed
            .invoke_plugin_rpc_output("subscriptions", "bytes", Some(json!({})))
            .await
            .unwrap(),
        paseo_client::PluginRpcOutput::Binary(vec![0, 255])
    );
    routed.close().await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

async fn routed_client(
    manager: &paseo_daemon::DaemonHandle,
    server_id: &str,
) -> Result<paseo_client::DaemonClient, paseo_client::ClientError> {
    use paseo_client::{ClientIdentity, DaemonClient};
    let home = tempfile::tempdir().unwrap();
    let identity = ClientIdentity::new(
        paseo_protocol::ClientType::Cli,
        "cli",
        "1.0.0",
        "cli-client-id",
    );
    DaemonClient::connect_routed(
        &manager.local_addr().to_string(),
        home.path(),
        Duration::from_secs(10),
        &identity,
        server_id,
    )
    .await
}

#[tokio::test]
async fn routed_client_config_subscription_and_disconnect() {
    use paseo_client::ClientError;
    use paseo_protocol::{
        MutableDaemonConfigPatch, SessionEventSubscription, SessionOutboundMessage,
    };

    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut admin = Client::connect(&a, None).await;
    let mut direct = Client::connect(&b, None).await;
    let server = connect_host(&mut admin, &b).await;
    let id = server.as_str().unwrap();
    assert!(matches!(
        routed_client(&a, "missing").await,
        Err(ClientError::Rpc { code: Some(code), message, .. })
            if code == "host_unknown" && message == "Unknown host missing"
    ));
    let mut client = routed_client(&a, id).await.unwrap();
    assert_eq!(client.server_info().server_id.as_str(), id);
    assert_eq!(
        client.get_daemon_config().await.unwrap().plugins_enabled,
        Some(false)
    );
    let subscription = client
        .observe_events(&[SessionEventSubscription::StatusDaemonConfigChanged], None)
        .await
        .unwrap()
        .unwrap()
        .subscription_id
        .unwrap();
    let updated = client
        .set_daemon_config(MutableDaemonConfigPatch {
            plugins_enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(updated.plugins_enabled, Some(true));
    let event = timeout(Duration::from_secs(5), client.next_session_message())
        .await
        .unwrap()
        .unwrap();
    let SessionOutboundMessage::OtherStatus { payload } = event else {
        panic!("expected config event from B");
    };
    assert_eq!(
        payload.str_field("subscriptionId"),
        Some(subscription.as_str())
    );
    assert_eq!(
        payload.daemon_config_changed().unwrap().unwrap().config["pluginsEnabled"],
        true
    );
    for (target, expected) in [(&mut direct, true), (&mut admin, false)] {
        let reply = target
            .request(
                json!({"type":"get_daemon_config_request"}),
                "get_daemon_config_response",
            )
            .await;
        assert_eq!(reply["config"]["pluginsEnabled"], expected);
    }

    b.shutdown().await.unwrap();
    let error = timeout(Duration::from_secs(5), client.next_session_message())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&error, ClientError::Closed { message } if message.starts_with("host_offline: ")),
        "{error:?}"
    );
    assert!(client.is_closed());
    assert!(matches!(
        client.get_daemon_config().await,
        Err(ClientError::Closed { .. })
    ));
    a.shutdown().await.unwrap();
}

pub(crate) async fn connect_host(admin: &mut Client, b: &paseo_daemon::DaemonHandle) -> Value {
    let sid = observe(admin).await;
    let id = add(admin, b.local_addr().to_string()).await;
    wait(admin, &sid, &id, "online").await["serverId"].clone()
}

fn open_request(server: &Value, scope: &str) -> Value {
    json!({"type":"hosts.route.open.request","serverId":server,"scopeId":scope})
}

async fn open(client: &mut Client, server: &Value, scope: &str) -> String {
    let result = client
        .request(open_request(server, scope), "hosts.route.open.response")
        .await;
    let route = result["routeId"].as_str().unwrap();
    uuid::Uuid::parse_str(route).unwrap();
    route.to_owned()
}

async fn send(client: &mut Client, route: &str, data: Value) {
    client.send_session(json!({"type":"hosts.route.frame.request","binary":false,"routeId":route,"data":data.to_string()})).await;
}

async fn inner(client: &mut Client, route: &str) -> Value {
    let frame = client.event("hosts.route.frame").await;
    assert_eq!(frame["subscriptionId"], route);
    assert_eq!(frame["binary"], false);
    let data: Value = serde_json::from_str(frame["data"].as_str().unwrap()).unwrap();
    assert_eq!(data["type"], "session");
    data["message"].clone()
}

fn hello() -> Value {
    json!({"type":"hello","clientId":"test","protocolVersion":1,"clientType":"cli",
        "capabilities":{"owned_subscriptions":true,"explicit_event_subscriptions":true,
        "plugin_binary_payloads":true,"project_updates":true,"compact_provider_snapshots":true},
        "auth":{"kind":"password","password":"discarded"}})
}

async fn handshake(client: &mut Client, route: &str) -> Value {
    send(client, route, hello()).await;
    let info = inner(client, route).await;
    assert_eq!(info["payload"]["status"], "server_info");
    info["payload"].clone()
}

async fn rpc(client: &mut Client, route: &str, mut request: Value, response: &str) -> Value {
    request["requestId"] = json!(uuid::Uuid::new_v4().to_string());
    send(client, route, json!({"type":"session","message":request})).await;
    let reply = inner(client, route).await;
    assert_eq!(reply["type"], response, "{reply}");
    assert_eq!(reply["payload"]["requestId"], request["requestId"]);
    reply["payload"].clone()
}

async fn clients(observer: &mut Client, expected: usize) {
    timeout(Duration::from_secs(5), async {
        loop {
            let reply = observer
                .request(
                    json!({"type":"diagnostics.request"}),
                    "diagnostics.response",
                )
                .await;
            if reply["diagnostic"]
                .as_str()
                .unwrap()
                .lines()
                .any(|s| s.trim() == format!("Connected clients: {expected}"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("virtual connection count");
}

#[tokio::test]
async fn routed_session_cleanup_and_socket_ownership() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let (mut client, info) = Client::connect_with_options(&a, None, true).await;
    let mut observer = Client::connect(&b, None).await;
    let server = connect_host(&mut client, &b).await;
    let route = open(&mut client, &server, "one").await;
    let first = handshake(&mut client, &route).await;
    assert_eq!(first["serverId"], server);
    assert_eq!(info["sourceId"], "owner");
    assert_eq!(
        first["sourceId"],
        format!("route:owner:{}:owner", info["serverId"].as_str().unwrap())
    );
    let second = open(&mut client, &server, "two").await;
    handshake(&mut client, &second).await;
    clients(&mut observer, 4).await; // observer, physical link, two virtual clients
    let mut foreign = Client::connect(&a, None).await;
    foreign
        .send_session(json!({"type":"hosts.route.close.request","routeId":route}))
        .await;
    foreign.request(json!({"type":"ping"}), "pong").await;
    let diag = rpc(
        &mut client,
        &route,
        json!({"type":"diagnostics.request"}),
        "diagnostics.response",
    )
    .await;
    assert!(
        diag["diagnostic"]
            .as_str()
            .unwrap()
            .contains(&b.local_addr().to_string())
    );
    client
        .send_session(json!({"type":"hosts.route.close.request","routeId":route}))
        .await;
    clients(&mut observer, 3).await;
    send(
        &mut client,
        &route,
        json!({"type":"session","message":{"type":"ping","requestId":"late"}}),
    )
    .await;
    rpc(&mut client, &second, json!({"type":"ping"}), "pong").await;
    client
        .send_session(json!({"type":"hosts.route.close.request","scopeId":"two"}))
        .await;
    clients(&mut observer, 2).await;
    let release = open(&mut client, &server, "release").await;
    handshake(&mut client, &release).await;
    client
        .request(
            json!({"type":"subscription.release.request","subscriptionId":release}),
            "subscription.release.response",
        )
        .await;
    clients(&mut observer, 2).await;
    let route = open(&mut client, &server, "disconnect").await;
    handshake(&mut client, &route).await;
    clients(&mut observer, 3).await;
    drop(client);
    clients(&mut observer, 2).await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn routed_events_permissions_and_one_hop() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut admin = Client::connect(&a, None).await;
    let mut other = Client::connect(&b, None).await;
    let server = connect_host(&mut admin, &b).await;
    let mut client = Client::connect(&a, Some(json!(["daemon.read"]))).await;
    let route = open(&mut client, &server, "observer").await;
    let mut message = hello();
    message["sessionPermissions"] = json!(["tunnel.manage"]);
    send(&mut client, &route, message).await;
    assert_eq!(
        inner(&mut client, &route).await["payload"]["permissions"],
        json!(["daemon.read"])
    );
    for (request, code) in [
        (open_request(&server, "hop"), "unsupported_capability"),
        (
            json!({"type":"hosts.link.open.request","channelId":"again"}),
            "unsupported_capability",
        ),
        (
            json!({"type":"hosts.remove.request","registrationId":"x"}),
            "permission_denied",
        ),
    ] {
        let failure = rpc(&mut client, &route, request, "rpc_error").await;
        assert_eq!(failure["code"], code);
    }
    let list = rpc(
        &mut client,
        &route,
        json!({"type":"hosts.list.request","observe":true}),
        "hosts.list.response",
    )
    .await;
    assert_eq!(list["directory"]["self"]["serverId"], server);
    let added = add(&mut other, b.local_addr().to_string()).await;
    let event = inner(&mut client, &route).await;
    assert_eq!(event["type"], "hosts.changed");
    assert_eq!(event["payload"]["subscriptionId"], list["subscriptionId"]);
    assert_eq!(
        event["payload"]["directory"]["hosts"][0]["registrationId"],
        added
    );
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn routed_errors_and_disconnect() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut client = Client::connect(&a, None).await;
    let unknown = client
        .request(open_request(&json!("missing"), "test"), "rpc_error")
        .await;
    assert_eq!(unknown["code"], "host_unknown");
    assert_eq!(unknown["error"], "Unknown host missing");
    let server = connect_host(&mut client, &b).await;
    let route = open(&mut client, &server, "bad").await;
    send(&mut client, &route, json!({"type":"ping"})).await;
    assert_eq!(
        client.event("hosts.route.closed").await,
        json!({"subscriptionId":route,"code":"invalid_message","message":"Expected hello"})
    );
    let route = open(&mut client, &server, "ok").await;
    handshake(&mut client, &route).await;
    b.shutdown().await.unwrap();
    let closed = client.event("hosts.route.closed").await;
    assert_eq!(closed["subscriptionId"], route);
    assert_eq!(closed["code"], "host_offline");
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn route_limits_are_per_socket_and_per_daemon() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut admin = Client::connect(&a, None).await;
    let server = connect_host(&mut admin, &b).await;
    let mut callers = Vec::new();
    for _ in 0..4 {
        let mut client = Client::connect(&a, None).await;
        for i in 0..32 {
            open(&mut client, &server, &i.to_string()).await;
        }
        let error = client
            .request(open_request(&server, "extra"), "rpc_error")
            .await;
        assert_eq!(error["code"], "resource_limit");
        assert_eq!(error["error"], "Too many routed sessions for this caller");
        callers.push(client);
    }
    let error = admin
        .request(open_request(&server, "extra"), "rpc_error")
        .await;
    assert_eq!(error["code"], "resource_limit");
    assert_eq!(error["error"], "Too many routed sessions");
    drop(callers);
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn protected_host_inherits_link_auth_on_routed_sessions() {
    use paseo_client::{ClientIdentity, DaemonClient};
    use paseo_protocol::{ClientType, DaemonSessionTransport, OptionalNullable};
    let ah = tempfile::tempdir().unwrap();
    let bh = tempfile::tempdir().unwrap();
    let hash = paseo_core::auth::bcrypt_hash("destination-password", 4).unwrap();
    std::fs::write(
        bh.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}},"pluginsEnabled":false}).to_string(),
    )
    .unwrap();
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut admin = Client::connect(&a, None).await;
    let sid = observe(&mut admin).await;
    let address = b.local_addr();
    let bad = add(&mut admin, format!("tcp://{address}?password=wrong")).await;
    let rejected = wait(&mut admin, &sid, &bad, "error").await;
    assert_eq!(rejected["error"]["code"], "authentication_failed");
    let good = add(
        &mut admin,
        format!("tcp://{address}?password=destination-password"),
    )
    .await;
    let host = wait(&mut admin, &sid, &good, "online").await;
    assert!(!host.to_string().contains("destination-password"));

    let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1", "route-id");
    identity.frame_codecs = Some(vec!["deflate-raw".into()]);
    let mut routed = DaemonClient::connect_routed(
        &format!("tcp://{}", a.local_addr()),
        ah.path(),
        Duration::from_secs(10),
        &identity,
        host["serverId"].as_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(routed.server_info().password_configured, Some(true));
    let sessions = routed.list_daemon_clients(true).await.unwrap().sessions;
    let current = sessions.iter().find(|s| s.is_current_session).unwrap();
    let parent = sessions
        .iter()
        .find(|s| s.serves_host_link == Some(true))
        .unwrap();
    assert_eq!(current.transport, DaemonSessionTransport::Via);
    assert_eq!(current.via_session_id.as_ref(), Some(&parent.session_id));
    assert_ne!(current.session_id, parent.session_id);
    assert_eq!(
        current.auth_method,
        OptionalNullable::Value("header_bearer".into())
    );
    assert_eq!(current.auth_method, parent.auth_method);
    assert_eq!(current.principal_id, parent.principal_id);
    assert_eq!(current.permissions, parent.permissions);
    routed
        .upload_file("test.txt", "text/plain", &vec![b'x'; 256 * 1024], None)
        .await
        .unwrap();
    routed.close().await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn routed_chunked_reply_over_protected_unix_carrier() {
    use paseo_client::{ClientIdentity, DaemonClient};
    use paseo_protocol::{
        ClientType, HostStatus, HostsAddInput, SessionInboundMessage, SessionOutboundMessage,
    };
    let ah = tempfile::tempdir_in("/tmp").unwrap();
    let bh = tempfile::tempdir().unwrap();
    let hash = paseo_core::auth::bcrypt_hash("manager-password", 4).unwrap();
    std::fs::write(
        ah.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}},"pluginsEnabled":false}).to_string(),
    )
    .unwrap();
    let (mut config, integrations) = crate::workspace_rpc::offline(ah.path());
    let endpoint = format!("unix://{}", ah.path().join("a.sock").display());
    config.listen = endpoint.clone();
    let a = paseo_daemon::start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let b = start(bh.path()).await;
    let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1", "unix-id");
    // Force the daemon to chunk the reply even though the repeated bytes compress well.
    identity.frame_codecs = Some(vec![]);
    let deadline = Duration::from_secs(10);
    let mut admin = DaemonClient::connect(&endpoint, ah.path(), deadline, &identity)
        .await
        .unwrap();
    admin.hosts_list(true).await.unwrap();
    admin
        .hosts_add(HostsAddInput {
            connection: b.listen_address(),
            label: None,
            metadata: None,
            source_key: None,
        })
        .await
        .unwrap();
    let server = timeout(deadline, async {
        loop {
            if let SessionOutboundMessage::HostsChanged { payload } =
                admin.next_session_message().await.unwrap()
                && let Some(host) = payload
                    .directory
                    .hosts
                    .into_iter()
                    .find(|host| host.status == HostStatus::Online)
            {
                return host.server_id.0.unwrap();
            }
        }
    })
    .await
    .unwrap();
    let mut routed =
        DaemonClient::connect_routed(&endpoint, ah.path(), deadline, &identity, &server)
            .await
            .unwrap();
    let id = "x".repeat(paseo_protocol::frame_transport::DAEMON_OUTBOUND_FRAME_BYTES + 1);
    let ping = SessionInboundMessage::Ping {
        request_id: id.clone(),
        client_sent_at: None,
    };
    let SessionOutboundMessage::Pong { payload } = routed.request(ping, &id).await.unwrap() else {
        panic!("expected routed pong");
    };
    assert_eq!(payload.request_id, id);
    routed.close().await;
    admin.close().await;
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn liveness_heartbeat_disconnects_silent_host_and_reconnects() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("hosts-liveness-test.json"),
        json!({"intervalMs": 150, "timeoutMs": 150}).to_string(),
    )
    .unwrap();
    let a = start(home.path()).await;
    let mut client = Client::connect(&a, None).await;
    let sid = observe(&mut client).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let pings = Arc::new(AtomicUsize::new(0));
    let server_pings = Arc::clone(&pings);
    let server = tokio::spawn(async move {
        let info = json!({"type":"session","message":{"type":"status","payload":{"status":"server_info","serverId":"silent","features":{"connectedHosts":true,"hostMultiplexing":true}}}});
        loop {
            let Ok(Ok((stream, _))) = timeout(Duration::from_secs(10), listener.accept()).await
            else {
                return;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                continue;
            };
            let Some(Ok(hello)) = ws.next().await else {
                continue;
            };
            assert_eq!(
                serde_json::from_str::<Value>(hello.to_text().unwrap()).unwrap()["hostLink"],
                true
            );
            ws.send(Message::text(info.to_string())).await.unwrap();
            // Never answer liveness pings on this connection.
            while let Some(frame) = ws.next().await {
                let Ok(frame) = frame else { break };
                if let Message::Text(text) = &frame
                    && serde_json::from_str::<Value>(text)
                        .ok()
                        .is_some_and(|v| v["type"] == "ping")
                {
                    server_pings.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });

    let id = add(&mut client, address).await;
    wait(&mut client, &sid, &id, "online").await;
    let offline = wait(&mut client, &sid, &id, "offline").await;
    assert_eq!(offline["error"]["code"], "host_offline");
    assert!(offline["nextRetryAt"].is_string());
    assert!(
        pings.load(Ordering::SeqCst) >= 1,
        "liveness ping was never sent"
    );
    // The reconnect path is exercised: the same silent destination comes online again.
    wait(&mut client, &sid, &id, "online").await;
    server.abort();
    a.shutdown().await.unwrap();
}

#[tokio::test]
async fn liveness_heartbeat_disconnects_when_link_writes_stall() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    timeout(Duration::from_secs(30), async {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("hosts-liveness-test.json"),
            json!({"intervalMs": 300, "timeoutMs": 300}).to_string(),
        )
        .unwrap();
        let a = start(home.path()).await;
        let mut observer = Client::connect(&a, None).await;
        let sid = observe(&mut observer).await;
        let mut sender = Client::connect(&a, None).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            async fn next_frame(
                ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            ) -> Message {
                loop {
                    let frame = ws.next().await.unwrap().unwrap();
                    if let Message::Text(text) = &frame
                        && serde_json::from_str::<Value>(text)
                            .ok()
                            .is_some_and(|v| v["type"] == "ping")
                    {
                        ws.send(Message::text(json!({"type":"pong"}).to_string()))
                            .await
                            .unwrap();
                        continue;
                    }
                    return frame;
                }
            }
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let hello = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(hello.to_text().unwrap()).unwrap()["hostLink"],
                true
            );
            let info = json!({"type":"session","message":{"type":"status","payload":{"status":"server_info","serverId":"stalled","features":{"connectedHosts":true,"hostMultiplexing":true}}}});
            ws.send(Message::text(info.to_string())).await.unwrap();
            // Admit one route so the client can push frames to this host link.
            let request = next_frame(&mut ws).await;
            let request: Value =
                serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["message"]["type"], "hosts.link.open.request");
            ws.send(Message::text(json!({"type":"session","message":{"type":"hosts.link.open.response","payload":{"requestId":request["message"]["requestId"],"routeId":"link-id","flowControl":true}}}).to_string())).await.unwrap();
            let forwarded = next_frame(&mut ws).await;
            let forwarded: Value =
                serde_json::from_str(forwarded.to_text().unwrap()).unwrap();
            assert_eq!(forwarded["message"]["routeId"], "link-id");
            ws.send(Message::text(json!({"type":"session","message":{"type":"hosts.route.frame","payload":{"subscriptionId":"link-id","binary":false,"data":info.to_string()}}}).to_string())).await.unwrap();
            // Wait for the stalled large frame, then stop reading while keeping the TCP
            // connection open and never answering liveness pings.
            loop {
                let frame = next_frame(&mut ws).await;
                if let Message::Text(text) = &frame
                    && text.len() > 256 * 1024
                {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });

        let id = add(&mut observer, address).await;
        let online = wait(&mut observer, &sid, &id, "online").await;
        assert!(online["error"].is_null());
        let server_id = online["serverId"].clone();
        let route = open(&mut sender, &server_id, "stalled").await;
        send(&mut sender, &route, hello()).await;
        assert_eq!(inner(&mut sender, &route).await["type"], "status");
        let flood = tokio::spawn(async move {
            let payload = "x".repeat(1024 * 1024);
            loop {
                sender
                    .send_session(json!({"type":"hosts.route.frame.request","binary":false,"routeId":route,"data":payload}))
                    .await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let offline = wait(&mut observer, &sid, &id, "offline").await;
        assert_eq!(offline["error"]["code"], "host_offline");
        assert!(offline["nextRetryAt"].is_string());
        flood.abort();
        server.abort();
        a.shutdown().await.unwrap();
    })
    .await
    .expect("link should expire liveness while blocked on writes");
}
