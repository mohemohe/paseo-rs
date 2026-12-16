use std::{fs, time::Duration};

use crate::fake_claude;
use crate::workspace_rpc::{Client, start};
use serde_json::json;
use tokio::time::timeout;

#[tokio::test]
async fn hello_alone_enables_legacy_permission_and_stream_delivery() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Ok(fake) = fake_claude::find() else {
        eprintln!(
            "skipping hello_alone_enables_legacy_permission_and_stream_delivery: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let (mut legacy, _) = Client::connect_with_options(&daemon, None, false).await;
    let (mut modern, _) = Client::connect_with_options(&daemon, None, true).await;
    let (mut streams_only, _) = Client::connect_with_capabilities(
        &daemon,
        None,
        Some(json!({"explicit_event_subscriptions":true})),
    )
    .await;
    let mut creator = Client::connect(&daemon, None).await;
    let created = creator
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":dir.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-deny"}
            }),
            "agent.create.response",
        )
        .await;
    let id = &created["agent"]["id"];
    assert!(id.is_string(), "{created}");
    let ack = creator
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"Hello"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");

    let permission = legacy.event("agent_permission_request").await;
    assert_eq!(&permission["agentId"], id);
    assert_eq!(permission["request"]["name"], "Bash");
    assert!(permission.get("subscriptionId").is_none());
    for client in [&mut legacy, &mut streams_only] {
        let stream = client.event("agent_stream").await;
        assert_eq!(&stream["agentId"], id);
        assert!(stream.get("subscriptionId").is_none());
    }
    creator
        .send_session(json!({
            "type":"agent_permission_response","agentId":id,
            "requestId":permission["request"]["id"],
            "response":{"behavior":"deny","message":"denied by test"}
        }))
        .await;
    let resolved = legacy.event("agent_permission_resolved").await;
    assert_eq!(&resolved["agentId"], id);
    for client in [&mut modern, &mut streams_only] {
        assert!(
            timeout(
                Duration::from_millis(250),
                client.event("agent_permission_request")
            )
            .await
            .is_err()
        );
    }
    daemon.shutdown().await.unwrap();
}
