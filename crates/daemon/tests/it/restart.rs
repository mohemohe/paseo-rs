use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    start_daemon_with_integrations,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message};

struct NoClaudeLogin;

impl ClaudeUsageBackend for NoClaudeLogin {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _path: &str, _access_token: &str) -> Result<ClaudeHttpResponse, String> {
        Err("no network in tests".to_owned())
    }
}

/// External integrations that never reach the real `gh`, Keychain or network.
fn offline_integrations(home: &TempDir) -> DaemonIntegrations {
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: home.path().join("missing-gh"),
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: "/nonexistent/paseo-tests/glab".into(),
        git_poll_interval: Duration::from_secs(60),
        commit_message_generator: std::sync::Arc::new(OfflineCommitMessageGenerator),
        claude_usage: std::sync::Arc::new(NoClaudeLogin),
    }
}

#[tokio::test]
async fn update_is_unsupported_and_restart_ack_precedes_owner_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let start = |listen| {
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_owned(),
                listen,
            },
            offline_integrations(&home),
        )
    };
    let handle = start(crate::ports::reserved_addr().to_string())
        .await
        .unwrap();
    let addr = handle.local_addr();
    let (client, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let owner = async move {
        let request = handle.wait_restart_request().await;
        assert_eq!(request.reason.as_deref(), Some("settings"));
        handle.shutdown().await.unwrap();
    };
    let session =
        async {
            let (mut tx, mut rx) = client.split();
            let mut receive = async || loop {
                let frame = rx.next().await.unwrap().unwrap();
                let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(value["type"], "session");
                if value["message"]["type"] != "activity_log" {
                    break value["message"].clone();
                }
            };
            tx.send(Message::text(json!({
            "type":"hello", "clientId":"restart-test", "clientType":"cli", "protocolVersion":1
        }).to_string())).await.unwrap();
            let info = receive().await;
            assert_eq!(info["payload"]["status"], "server_info");
            let features = &info["payload"]["features"];
            assert_eq!(features["usageSources"], true);
            assert!(features.get("daemonSelfUpdate").is_none());
            assert_eq!(features["providerUsageList"], true);
            assert_eq!(features["pluginAuthentication"], true);

            let mut send = async |message: Value| {
                tx.send(Message::text(
                    json!({"type":"session", "message":message}).to_string(),
                ))
                .await
                .unwrap();
            };
            send(json!({"type":"daemon.update.request","requestId":"update"})).await;
            let update = receive().await;
            assert_eq!(update["type"], "daemon.update.response");
            let payload = &update["payload"];
            assert_eq!(payload["requestId"], "update");
            assert_eq!(payload["success"], false);
            assert!(
                payload["error"]
                    .as_str()
                    .is_some_and(|error| !error.is_empty())
            );
            assert_eq!(payload["previousVersion"], env!("CARGO_PKG_VERSION"));
            assert_eq!(payload.get("newVersion"), Some(&Value::Null));

            send(json!({
                "type":"restart_server_request", "requestId":"restart",
                "reason":"settings", "killTerminals":false
            }))
            .await;
            assert_eq!(
                receive().await,
                json!({
                    "type":"status", "payload":{
                        "status":"restart_requested", "clientId":"restart-test",
                        "requestId":"restart", "reason":"settings"
                    }
                })
            );
        };
    timeout(Duration::from_secs(5), async {
        tokio::join!(owner, session)
    })
    .await
    .expect("restart timed out");
    let restarted = start(addr.to_string()).await.unwrap();
    assert_eq!(restarted.local_addr(), addr);
    restarted.shutdown().await.unwrap();
}
