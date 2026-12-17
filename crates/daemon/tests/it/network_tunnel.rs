use crate::workspace_rpc::{Client, offline, start};
use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    DaemonHandle, integrations::OfflineNetworkInterfaces, start_daemon_with_integrations,
};
use paseo_protocol::{
    decode_host_route_frame, encode_host_route_frame,
    network_tunnel::{CloseReason, Frame, Payload, decode, encode},
};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const SET: &str = "daemon.tailscale.set.request";
const RESPONSE: &str = "daemon.tailscale.set.response";
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn pairing_requires_access_manage_and_replies_when_unsupported() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let kind = "daemon.get_pairing_offer.request";
    for (permission, code) in [
        ("access.manage", "mvp_unsupported"),
        ("daemon.manage", "access_denied"),
    ] {
        let mut client = Client::connect(&daemon, Some(json!([permission]))).await;
        let reply = client
            .request(json!({"type": kind, "requestId": "pair"}), "rpc_error")
            .await;
        assert_eq!(reply["requestId"], "pair");
        assert_eq!(reply["requestType"], kind);
        assert_eq!(reply["code"], code);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn tickets_and_permissions() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&daemon, None, true).await;
    assert_eq!(info["features"]["providerShownModels"], true);
    assert_eq!(info["features"]["tailscale"], true);
    assert_eq!(info["features"]["networkTunnel"], true);
    assert_eq!(info["features"]["routedNetworkTunnel"], true);
    let request = json!({"type":"network.tunnel.create_ticket.request"});
    let mut previous = String::new();
    for _ in 0..2 {
        let before = now();
        let result = client
            .request(request.clone(), "network.tunnel.create_ticket.response")
            .await;
        let ticket = result["ticket"].as_str().unwrap();
        assert_eq!(ticket.len(), 43);
        assert!(
            ticket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        );
        assert_ne!(ticket, previous);
        previous = ticket.to_string();
        assert!(
            (before + 30000..=now() + 30000).contains(&result["expiresAtMs"].as_u64().unwrap())
        );
    }
    let mut limited = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    assert_eq!(
        limited.request(request, "rpc_error").await["code"],
        "access_denied"
    );
    daemon.shutdown().await.unwrap();
}
#[tokio::test]
async fn missing_interface() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let result = client
        .request(json!({"type":SET,"enabled":true}), "rpc_error")
        .await;
    assert_eq!(result["code"], "handler_error");
    assert_eq!(result["error"], "Request failed: Tailscale is not running");
    daemon.shutdown().await.unwrap();
}

async fn disable_from_extra(address: &str) {
    let (mut socket, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();
    socket.send(Message::text(json!({"type":"hello","protocolVersion":1,"clientType":"cli","clientId":"tailnet-test"}).to_string())).await.unwrap();
    for confirmed in [false, true] {
        let id = confirmed.to_string();
        socket.send(Message::text(json!({"type":"session","message":{"type":SET,"enabled":false,"confirmed":confirmed,"requestId":id}}).to_string())).await.unwrap();
        loop {
            let frame = socket.next().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            let payload = &value["message"]["payload"];
            if payload["requestId"] == id {
                assert_eq!(value["message"]["type"], RESPONSE);
                assert_eq!(payload["confirmationRequired"], !confirmed);
                assert_eq!(
                    payload["tailscale"]["disconnectsCurrentConnection"],
                    !confirmed
                );
                assert_eq!(
                    payload["tailscale"]["state"],
                    if confirmed { "off" } else { "on" }
                );
                break;
            }
        }
    }
}

#[tokio::test]
async fn toggle_persist_restart_and_confirm() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    std::fs::write(&path, r#"{"daemon":{"listen":"0"},"pluginsEnabled":false}"#).unwrap();
    let saved = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
    let (mut config, mut integrations) = offline(home.path());
    integrations.network_interfaces = Arc::new(OfflineNetworkInterfaces {
        detected_ip: Some("::1".parse().unwrap()),
        ..Default::default()
    });
    config.listen = crate::ports::reserved_addr().to_string();
    let daemon = start_daemon_with_integrations(config.clone(), integrations.clone())
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    let address = format!("[::1]:{}", daemon.local_addr().port());
    for _ in 0..2 {
        let result = client
            .request(json!({"type":SET,"enabled":true}), RESPONSE)
            .await;
        assert_eq!(result["confirmationRequired"], false);
        assert_eq!(result["tailscale"]["address"], address);
        assert!(matches!(
            result["tailscale"]["state"].as_str(),
            Some("on" | "waiting")
        ));
        assert_eq!(result["extraListeners"].as_array().unwrap().len(), 1);
        assert_eq!(result["extraListeners"][0]["address"], address);
        assert_eq!(saved()["daemon"]["listen"], format!("0,{address}"));
        assert_eq!(saved()["pluginsEnabled"], false);
    }
    // A waiting extra must coexist with the Tailscale entry across reloads.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let waiting = occupied.local_addr().unwrap().to_string();
    for (listen, count) in [
        (format!("0,{address},{waiting}"), 2),
        (format!("0,{address}"), 1),
    ] {
        let mut config = saved();
        config["daemon"]["listen"] = json!(listen);
        std::fs::write(&path, config.to_string()).unwrap();
        let result = client
            .request(
                json!({"type":"daemon.config.reload.request"}),
                "daemon.config.reload.response",
            )
            .await;
        assert_eq!(result["appliedPaths"], json!(["daemon.listen"]));
        assert_eq!(result["restartRequiredPaths"], json!([]));
        let result = client
            .request(
                json!({"type":"daemon.get_status.request","includeProviders":false}),
                "daemon.get_status.response",
            )
            .await;
        assert_eq!(result["tailscale"]["address"], address);
        let extras = result["extraListeners"].as_array().unwrap();
        assert_eq!(extras.len(), count);
        assert_eq!(extras[0]["address"], address);
        if count == 2 {
            assert_eq!(extras[1], json!({"address":waiting,"state":"waiting"}));
        }
    }
    drop(occupied);
    let main = daemon.local_addr();
    config.listen = main.to_string();
    daemon.shutdown().await.unwrap();
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(daemon.local_addr(), main);
    let status = || json!({"type":"daemon.get_status.request","includeProviders":false});
    let result = client.request(status(), "daemon.get_status.response").await;
    assert_eq!(result["extraListeners"][0]["address"], address);
    if result["tailscale"]["state"] == "on" {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            disable_from_extra(&address),
        )
        .await
        .unwrap();
        eprintln!("Confirmed disable over the live extra listener");
    } else {
        assert_eq!(result["tailscale"]["state"], "waiting");
        assert!(std::net::TcpListener::bind(&address).is_err());
        client
            .request(
                json!({"type":SET,"enabled":false,"confirmed":true}),
                RESPONSE,
            )
            .await;
    }
    let result = client.request(status(), "daemon.get_status.response").await;
    assert_eq!(result["tailscale"]["state"], "off");
    assert_eq!(result["extraListeners"], json!([]));
    assert_eq!(saved()["daemon"]["listen"], "0");
    daemon.shutdown().await.unwrap();
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ticket(client: &mut Client) -> Value {
    client
        .request(
            json!({"type":"network.tunnel.create_ticket.request"}),
            "network.tunnel.create_ticket.response",
        )
        .await["ticket"]
        .clone()
}

fn ready() -> Value {
    json!({"type":"tunnel_ready","maxFramePayloadBytes":65536,"initialStreamWindowBytes":524288,"initialConnectionWindowBytes":4194304})
}

async fn next(socket: &mut Socket) -> Message {
    timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("tunnel timeout")
        .unwrap()
        .unwrap()
}

async fn handshake(daemon: &DaemonHandle, ticket: &Value) -> (Socket, Value) {
    let (mut socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    socket
        .send(Message::text(
            json!({"type":"tunnel_hello","ticket":ticket}).to_string(),
        ))
        .await
        .unwrap();
    let response = serde_json::from_str(next(&mut socket).await.to_text().unwrap()).unwrap();
    (socket, response)
}

async fn expect_close(socket: &mut Socket, code: u16, reason: Option<&str>) {
    let Message::Close(Some(close)) = next(socket).await else {
        panic!("expected WebSocket close")
    };
    assert_eq!(u16::from(close.code), code);
    if let Some(reason) = reason {
        assert_eq!(close.reason.as_str(), reason);
    }
}

fn bytes(stream_id: u32, payload: Payload) -> Vec<u8> {
    encode(&Frame {
        stream_id,
        flags: 0,
        payload,
    })
    .unwrap()
}

async fn send(socket: &mut Socket, id: u32, payload: Payload) {
    socket
        .send(Message::binary(bytes(id, payload)))
        .await
        .unwrap();
}

async fn receive(socket: &mut Socket, id: u32) -> Payload {
    let message = next(socket).await;
    assert!(message.is_binary(), "{message:?}");
    let frame = decode(&message.into_data()).unwrap();
    assert_eq!(frame.stream_id, id);
    frame.payload
}

async fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = connection.split();
        tokio::io::copy(&mut reader, &mut writer).await.unwrap();
    });
    port
}

#[tokio::test]
async fn direct_echo_credit_and_single_use() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let key = ticket(&mut client).await;
    let (mut socket, response) = handshake(&daemon, &key).await;
    assert_eq!(response, ready());
    for invalid in [key, json!("garbage")] {
        let (mut rejected, response) = handshake(&daemon, &invalid).await;
        assert_eq!(
            response,
            json!({"type":"tunnel_error","code":"invalid_ticket","message":"Tunnel ticket is invalid, expired, or already used"})
        );
        expect_close(&mut rejected, 4401, None).await;
    }

    send(
        &mut socket,
        1,
        Payload::Open {
            host: "localhost".into(),
            port: echo().await,
        },
    )
    .await;
    assert_eq!(
        receive(&mut socket, 1).await,
        Payload::Opened {
            initial_window_bytes: 524288
        }
    );

    // Two maximum-size frames consume a quarter of the stream receive window.
    let mut expected = Vec::new();
    for byte in [0, 255] {
        let chunk = vec![byte; 65536];
        expected.extend_from_slice(&chunk);
        send(&mut socket, 1, Payload::Data(chunk)).await;
    }
    send(&mut socket, 1, Payload::HalfClose).await;
    let mut echoed = Vec::new();
    let mut credit = 0;
    loop {
        match receive(&mut socket, 1).await {
            Payload::Data(data) => echoed.extend(data),
            Payload::WindowUpdate { credit_bytes } => credit += credit_bytes,
            Payload::HalfClose => break,
            unexpected => panic!("unexpected echo frame {unexpected:?}"),
        }
    }
    assert_eq!(credit, 131072);
    assert_eq!(echoed, expected);
    send(
        &mut socket,
        1,
        Payload::Close {
            reason: CloseReason::Normal,
            message: None,
        },
    )
    .await;
    send(&mut socket, 0, Payload::Ping(vec![0, 254, 255])).await;
    assert_eq!(
        receive(&mut socket, 0).await,
        Payload::Pong(vec![0, 254, 255])
    );
    daemon.shutdown().await.unwrap();
    expect_close(&mut socket, 1001, Some("Server shutting down")).await;
}

#[tokio::test]
async fn destination_and_protocol_errors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let (mut socket, response) = handshake(&daemon, &ticket(&mut client).await).await;
    assert_eq!(response, ready());

    // A bound, non-listening socket can time out on macOS. Probe below the
    // ephemeral range so parallel tests binding port 0 cannot take the port.
    let refused = (19001..19006)
        .find(|&port| {
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(100))
                .is_err_and(|err| err.kind() == std::io::ErrorKind::ConnectionRefused)
        })
        .expect("expected a refused loopback port");
    for (id, host, port, expected) in [
        (1, "127.0.0.1", refused, CloseReason::ConnectRefused),
        (2, "169.254.169.254", 80, CloseReason::PolicyDenied),
    ] {
        send(
            &mut socket,
            id,
            Payload::Open {
                host: host.into(),
                port,
            },
        )
        .await;
        let frame = receive(&mut socket, id).await;
        assert!(
            matches!(frame, Payload::Close { reason, .. } if reason == expected),
            "{frame:?}"
        );
    }
    send(
        &mut socket,
        0,
        Payload::WindowUpdate {
            credit_bytes: u32::MAX,
        },
    )
    .await;
    expect_close(&mut socket, 1008, Some("Connection send window overflow")).await;
    for (message, reason) in [
        (Message::text("text"), "Expected binary tunnel frame"),
        (
            Message::binary(vec![0]),
            "Expected at least 16 bytes, got 1",
        ),
        (
            Message::binary(bytes(
                1,
                Payload::Opened {
                    initial_window_bytes: 1,
                },
            )),
            "Unexpected Opened frame from client",
        ),
    ] {
        let (mut socket, response) = handshake(&daemon, &ticket(&mut client).await).await;
        assert_eq!(response, ready());
        socket.send(message).await.unwrap();
        expect_close(&mut socket, 1002, Some(reason)).await;
    }
    daemon.shutdown().await.unwrap();
}

async fn routed_text(client: &mut Client, route: &str, message: Value) -> Value {
    client
        .send_session(json!({
            "type":"hosts.route.frame.request","binary":false,
            "routeId":route,"data":message.to_string()
        }))
        .await;
    let response = client.event("hosts.route.frame").await;
    assert_eq!(response["subscriptionId"], route);
    assert_eq!(response["binary"], false);
    serde_json::from_str(response["data"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn virtual_permission_ceiling() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let key = ticket(&mut owner).await;
    let mut link = Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let opened = link
        .request(
            json!({"type":"hosts.link.open.request","channelId":"restricted","flowControl":true}),
            "hosts.link.open.response",
        )
        .await;
    let response = routed_text(
        &mut link,
        opened["routeId"].as_str().unwrap(),
        json!({"type":"tunnel_hello","ticket":key}),
    )
    .await;
    assert_eq!(
        response,
        json!({"type":"tunnel_error","code":"unauthorized","message":"Principal is not authorized to open network tunnels"})
    );
    let (mut rejected, response) = handshake(&daemon, &key).await;
    assert_eq!(response["code"], "invalid_ticket");
    expect_close(&mut rejected, 4401, None).await;
    daemon.shutdown().await.unwrap();
}

async fn open_route(client: &mut Client, server: &Value, scope: &str) -> String {
    client
        .request(
            json!({"type":"hosts.route.open.request","scopeId":scope,"serverId":server}),
            "hosts.route.open.response",
        )
        .await["routeId"]
        .as_str()
        .unwrap()
        .into()
}

async fn routed_binary(client: &mut Client, route: &str, payload: Payload) -> Payload {
    client
        .send_binary(encode_host_route_frame(route, &bytes(1, payload)).unwrap())
        .await;
    let outer = client.binary().await;
    assert_eq!(outer[0], 0x30);
    let (id, data) = decode_host_route_frame(&outer).unwrap();
    assert_eq!(id, route);
    let frame = decode(data).unwrap();
    assert_eq!(frame.stream_id, 1);
    frame.payload
}

#[tokio::test]
async fn routed_ticket_and_echo() {
    let (ah, bh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(ah.path()).await;
    let b = start(bh.path()).await;
    let mut client = Client::connect(&a, None).await;
    client
        .request(
            json!({"type":"hosts.list.request","observe":true}),
            "hosts.list.response",
        )
        .await;
    let added = client
        .request(
            json!({"type":"hosts.add.request","input":{"connection":b.local_addr().to_string()}}),
            "hosts.add.response",
        )
        .await;
    let server = timeout(Duration::from_secs(20), async {
        loop {
            let event = client.event("hosts.changed").await;
            if let Some(host) = event["directory"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| {
                    row["registrationId"] == added["host"]["registrationId"]
                        && row["status"] == "online"
                })
            {
                break host["serverId"].clone();
            }
        }
    })
    .await
    .expect("B online");
    let session = open_route(&mut client, &server, "session").await;
    let hello = json!({
        "type":"hello","clientId":"tunnel-test","protocolVersion":1,"clientType":"cli",
        "capabilities":{"owned_subscriptions":true,"explicit_event_subscriptions":true}
    });
    let info = routed_text(&mut client, &session, hello).await;
    assert_eq!(info["message"]["payload"]["serverId"], server);
    assert_eq!(
        info["message"]["payload"]["features"]["routedNetworkTunnel"],
        true
    );
    let request = json!({
        "type":"session",
        "message":{"type":"network.tunnel.create_ticket.request","requestId":"ticket"}
    });
    let reply = routed_text(&mut client, &session, request).await;
    assert_eq!(
        reply["message"]["type"], "network.tunnel.create_ticket.response",
        "{reply}"
    );
    let route = open_route(&mut client, &server, "tunnel").await;
    let response = routed_text(
        &mut client,
        &route,
        json!({"type":"tunnel_hello","ticket":reply["message"]["payload"]["ticket"]}),
    )
    .await;
    assert_eq!(response, ready());

    let opened = routed_binary(
        &mut client,
        &route,
        Payload::Open {
            host: "127.0.0.1".into(),
            port: echo().await,
        },
    )
    .await;
    assert_eq!(
        opened,
        Payload::Opened {
            initial_window_bytes: 524288
        }
    );
    let echo = routed_binary(&mut client, &route, Payload::Data(vec![255])).await;
    assert_eq!(echo, Payload::Data(vec![255]));
    assert_eq!(
        routed_binary(&mut client, &route, Payload::HalfClose).await,
        Payload::HalfClose
    );
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_tailnet_listener_requires_daemon_password() {
    use paseo_client::{ClientIdentity, DaemonClient};
    let home = tempfile::tempdir().unwrap();
    let hash = paseo_core::auth::bcrypt_hash("tailnet-password", 4).unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"listen":"0","auth":{"password":hash}},"pluginsEnabled":false})
            .to_string(),
    )
    .unwrap();
    let (config, mut integrations) = offline(home.path());
    integrations.network_interfaces = Arc::new(OfflineNetworkInterfaces {
        detected_ip: Some("::1".parse().unwrap()),
        ..Default::default()
    });
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let identity = ClientIdentity::new(paseo_protocol::ClientType::Cli, "cli", "1", "tailnet-id");
    let mut admin = DaemonClient::connect(
        &daemon.listen_address(),
        home.path(),
        Duration::from_secs(10),
        &identity,
    )
    .await
    .unwrap();
    admin.daemon_tailscale_set(true, None).await.unwrap();
    let address = format!("[::1]:{}", daemon.local_addr().port());
    assert_eq!(
        daemon.restart_listen(),
        format!("{},{address}", daemon.listen_address())
    );
    let (mut socket, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();
    socket.send(Message::text(json!({"type":"hello","clientType":"cli","protocolVersion":1,"clientId":"unauthenticated","capabilities":{"hello_rejection":true}}).to_string())).await.unwrap();
    let rejection: Value =
        serde_json::from_str(next(&mut socket).await.to_text().unwrap()).unwrap();
    assert_eq!(rejection["type"], "hello.rejected");
    assert_eq!(rejection["reason"], "password_required");
    expect_close(&mut socket, 4401, Some("Password required")).await;
    let authenticated = DaemonClient::connect(
        &format!("tcp://{address}?password=tailnet-password"),
        home.path(),
        Duration::from_secs(10),
        &identity,
    )
    .await
    .unwrap();
    authenticated.close().await;
    admin.daemon_tailscale_set(false, Some(true)).await.unwrap();
    assert_eq!(daemon.restart_listen(), daemon.listen_address());
    admin.close().await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_connection_cannot_dial_daemon_listener() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut restricted = Client::connect(&daemon, Some(json!(["workspace.write"]))).await;
    let (mut socket, response) = handshake(&daemon, &ticket(&mut restricted).await).await;
    assert_eq!(response, ready());
    let addr = daemon.local_addr();
    for (id, host) in [
        (1, addr.ip().to_string()),
        (2, "::ffff:127.0.0.1".into()),
        (3, "localhost".into()),
    ] {
        send(
            &mut socket,
            id,
            Payload::Open {
                host,
                port: addr.port(),
            },
        )
        .await;
        let frame = receive(&mut socket, id).await;
        assert!(
            matches!(
                &frame,
                Payload::Close {
                    reason: CloseReason::PolicyDenied,
                    message: Some(message),
                } if message == "Daemon listener is blocked by tunnel policy"
            ),
            "{frame:?}"
        );
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn both_tunnel_paths_allow_configured_extra_listener() {
    use paseo_daemon::integrations::{FakeTunnelProvider, TunnelEvent};
    use paseo_protocol::TunnelAvailability;

    let home = tempfile::tempdir().unwrap();
    let (mut config, mut integrations) = offline(home.path());
    let extra = crate::ports::reserved_addr();
    config.listen = format!("0,{extra},{extra}");
    let fake = Arc::new(FakeTunnelProvider::new(
        "demo",
        TunnelAvailability::Available { detail: None },
        vec![TunnelEvent::Ready {
            url: "https://demo.example.test".into(),
            stability: None,
            detail: None,
        }],
    ));
    integrations.tunnels.push(fake.clone());
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    assert_eq!(daemon.extra_local_addrs(), vec![extra]);
    let mut client = Client::connect(&daemon, None).await;
    let opened = client
        .request(
            json!({"type":"tunnel.exposure.open.request","providerId":"demo",
        "host":"127.0.0.1","port":extra.port()}),
            "tunnel.exposure.open.response",
        )
        .await;
    assert_eq!(opened["exposure"]["state"], "ready");
    assert_eq!(fake.opens().len(), 1);

    let (mut socket, response) = handshake(&daemon, &ticket(&mut client).await).await;
    assert_eq!(response, ready());
    send(
        &mut socket,
        1,
        Payload::Open {
            host: "127.0.0.1".into(),
            port: extra.port(),
        },
    )
    .await;
    assert_eq!(
        receive(&mut socket, 1).await,
        Payload::Opened {
            initial_window_bytes: 524288
        }
    );
    send(
        &mut socket,
        1,
        Payload::Close {
            reason: CloseReason::Normal,
            message: None,
        },
    )
    .await;
    daemon.shutdown().await.unwrap();
}
