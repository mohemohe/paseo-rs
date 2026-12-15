#[path = "../../desktop/tests/support/offline_daemon.rs"]
mod offline_daemon;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonLaunchOptions, start_daemon_with_integrations_and_options};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[tokio::test]
async fn managed_status_and_shutdown_ack_before_teardown() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"enabled":false}}}}).to_string(),
    )
    .unwrap();
    let handle = start_daemon_with_integrations_and_options(
        DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".to_owned(),
        },
        DaemonLaunchOptions {
            desktop_managed: true,
            listen_override: false,
        },
        offline_daemon::integrations(),
    )
    .await
    .unwrap();
    let path = home.path().join("paseo.pid");
    let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["desktopManaged"], true);
    let addr = handle.local_addr();
    let (client, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let owner = async move {
        handle.wait_shutdown_request().await;
        handle.shutdown().await.unwrap();
    };
    let session = async {
        let (mut tx, mut rx) = client.split();
        let mut receive = async || loop {
            let frame = rx.next().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(value["type"], "session");
            if value["message"]["type"] != "activity_log" {
                break value["message"].clone();
            }
        };
        tx.send(Message::text(
            json!({
                "type":"hello", "clientId":"ops-test", "clientType":"cli", "protocolVersion":1
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let info = receive().await;
        assert_eq!(info["payload"]["status"], "server_info");
        let mut send = async |message: Value| {
            tx.send(Message::text(
                json!({"type":"session", "message":message}).to_string(),
            ))
            .await
            .unwrap();
        };

        send(json!({"type":"daemon.get_status.request","requestId":"status"})).await;
        let reply = receive().await;
        assert_eq!(reply["type"], "daemon.get_status.response");
        let payload = &reply["payload"];
        assert_eq!(payload["requestId"], "status");
        assert_eq!(payload["pid"], std::process::id());
        assert_eq!(payload["listen"], addr.to_string());
        assert_eq!(payload["startedAt"], record["startedAt"]);
        assert!(payload["startedAt"].as_str().unwrap().ends_with('Z'));
        assert_eq!(payload["serverId"], info["payload"]["serverId"]);
        assert_eq!(payload["version"], info["payload"]["version"]);
        assert_eq!(
            payload["nodePath"],
            std::env::current_exe().unwrap().to_str().unwrap()
        );
        assert_eq!(
            payload["providers"],
            json!([{"provider":"claude","available":false,"error":null}])
        );
        send(
            json!({"type":"daemon.get_status.request","requestId":"skip","includeProviders":false}),
        )
        .await;
        assert_eq!(receive().await["payload"]["providers"], json!([]));
        #[cfg(unix)]
        {
            std::fs::write(
                home.path().join("config.json"),
                json!({"agents":{"providers":{"claude":{"command":["/bin/sh","-c","exit 1"]}}}})
                    .to_string(),
            )
            .unwrap();
            send(json!({"type":"daemon.get_status.request","requestId":"failed","includeProviders":true})).await;
            let failed = receive().await;
            assert_eq!(failed["type"], "daemon.get_status.response");
            assert_eq!(failed["payload"]["providers"], json!([]));
        }
        send(json!({"type":"shutdown_server_request","requestId":"stop"})).await;
        assert_eq!(
            receive().await,
            json!({"type":"status","payload":{"status":"shutdown_requested","clientId":"ops-test","requestId":"stop"}})
        );
    };
    timeout(Duration::from_secs(10), async {
        tokio::join!(owner, session)
    })
    .await
    .expect("daemon ops timed out");
    assert!(!path.exists());
}
