use crate::workspace_rpc::{Client, offline, start};
use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{integrations::OfflineNetworkInterfaces, start_daemon_with_integrations};
use serde_json::{Value, json};
use std::{sync::Arc, time::SystemTime};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const SET: &str = "daemon.tailscale.set.request";
const RESPONSE: &str = "daemon.tailscale.set.response";
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn tickets_and_permissions() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&daemon, None, true).await;
    assert_eq!(info["features"]["tailscale"], true);
    assert_ne!(info["features"]["networkTunnel"], true);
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
    assert_eq!(result["error"], "Tailscale is not running");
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
    config.listen = saved()["daemon"]["listen"].as_str().unwrap().into();
    daemon.shutdown().await.unwrap();
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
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
