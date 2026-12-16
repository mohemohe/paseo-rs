use crate::workspace_rpc::{Client, start};
use paseo_protocol::{
    BrowserAutomationCommand, BrowserAutomationCommandName, BrowserAutomationErrorCode,
};
use serde_json::{Value, json};

fn list_tabs() -> BrowserAutomationCommand {
    BrowserAutomationCommand {
        command: BrowserAutomationCommandName::ListTabs,
        args: json!({}),
    }
}

async fn next_execution(client: &mut Client) -> Value {
    loop {
        let message = client.next().await;
        if message["type"] == "browser.automation.execute.request" {
            assert!(message.get("payload").is_none());
            assert_eq!(
                message["command"],
                json!({"command":"list_tabs", "args":{}})
            );
            assert!(!message["requestId"].as_str().unwrap().is_empty());
            return message;
        }
    }
}

async fn release(client: &mut Client, id: &str) {
    let released = client
        .request(
            json!({"type":"subscription.release.request", "requestId":"release", "subscriptionId":id}),
            "subscription.release.response",
        )
        .await;
    assert_eq!(
        released,
        json!({"requestId":"release", "subscriptionId":id})
    );
}

fn registration() -> Value {
    json!({
        "type": "browser.host.register.request",
        "requestId": "register",
        "hostKind": "desktop",
        "label": "Test browser",
        "instanceId": "86560889-f318-48ab-9d11-352e0d53877a",
        "supportedCommands": ["list_tabs", "snapshot"]
    })
}

fn execution_response() -> Value {
    json!({
        "type": "browser.automation.execute.response",
        "payload": {
            "requestId": "unknown-execution",
            "ok": false,
            "error": {"code": "browser_timeout", "message": "Timed out"}
        }
    })
}

#[tokio::test]
async fn only_registered_owner_can_resolve_execution() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["workspace.write"]))).await;
    let registered = client
        .request(registration(), "browser.host.register.response")
        .await;
    let id = registered["subscriptionId"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_eq!(
        registered,
        json!({"requestId":"register", "subscriptionId":id})
    );

    let broker = daemon.browser_tools();
    let unsupported = BrowserAutomationCommand {
        command: BrowserAutomationCommandName::NewTab,
        args: json!({}),
    };
    let error = broker
        .execute(unsupported, Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserAutomationErrorCode::BrowserUnsupported);

    let dialogs = json!([{
        "type":"prompt", "message":"Name?", "action":"accepted", "promptText":"Ada", "timestamp":42.0
    }]);
    let result = json!({"command":"list_tabs","tabs":[]});
    let (outcome, ()) = tokio::join!(broker.execute(list_tabs(), Default::default()), async {
        let request = next_execution(&mut client).await;
        assert_eq!(request["subscriptionId"], id);

        // A different registered host knows the request ID. Wait for its
        // release response before letting the actual owner reply.
        let mut other = Client::connect(&daemon, None).await;
        let mut second = registration();
        second["instanceId"] = json!(uuid::Uuid::new_v4().to_string());
        let reply = other
            .request(second, "browser.host.register.response")
            .await;
        let mut forged = execution_response();
        forged["payload"]["requestId"] = request["requestId"].clone();
        other.send_session(forged).await;
        release(&mut other, reply["subscriptionId"].as_str().unwrap()).await;

        client
            .send_session(json!({
                "type":"browser.automation.execute.response",
                "payload":{
                    "requestId":request["requestId"], "ok":true, "result":result, "dialogs":dialogs
                }
            }))
            .await;
    });
    let reply = outcome.unwrap();
    assert_eq!(reply.result, result);
    assert_eq!(json!(reply.dialogs), dialogs);
    client.send_session(execution_response()).await;
    release(&mut client, id).await;
    assert!(
        client
            .events
            .iter()
            .all(|event| event["payload"]["requestId"] != "unknown-execution")
    );
    let error = broker
        .execute(list_tabs(), Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserAutomationErrorCode::BrowserNoHost);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_legacy_hello_registers_and_disconnect_fails_pending_execution() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let broker = daemon.browser_tools();
    let capability = json!({"supportedCommands":["future", "list_tabs", "list_tabs"]});
    let (mut modern, _) = Client::connect_with_capabilities(
        &daemon,
        None,
        Some(json!({"owned_subscriptions":true, "browser_host":capability})),
    )
    .await;
    // Wait for hello processing to finish before consulting the broker.
    release(&mut modern, "unused").await;
    let error = broker
        .execute(list_tabs(), Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserAutomationErrorCode::BrowserNoHost);

    let (mut legacy, _) =
        Client::connect_with_capabilities(&daemon, None, Some(json!({"browser_host":capability})))
            .await;
    release(&mut legacy, "unused").await;
    let (outcome, ()) = tokio::join!(
        broker.execute(list_tabs(), Default::default()),
        async move {
            let request = next_execution(&mut legacy).await;
            assert!(request.get("subscriptionId").is_none());
            drop(legacy);
        }
    );
    let error = outcome.unwrap_err();
    assert_eq!(error.code, BrowserAutomationErrorCode::BrowserNoHost);
    assert!(error.retryable);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn registration_and_execution_response_require_workspace_write() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let denied = reader.request(registration(), "rpc_error").await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(denied["requestType"], "browser.host.register.request");

    // Client::request would inject an extra top-level requestId.
    reader.send_session(execution_response()).await;
    let denied = reader.event("rpc_error").await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(denied["requestType"], "browser.automation.execute.response");
    assert_eq!(denied["requestId"], "unknown-execution");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_registrations_are_rejected() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for (field, invalid) in [
        ("hostKind", json!("")),
        ("label", json!("")),
        ("label", json!("x".repeat(161))),
        ("instanceId", json!("not-a-uuid")),
        ("supportedCommands", json!([])),
        ("supportedCommands", json!(["list_tabs", "unknown"])),
    ] {
        let mut request = registration();
        request[field] = invalid;
        let error = client.request(request, "rpc_error").await;
        assert_eq!(error["requestType"], "browser.host.register.request");
    }
    daemon.shutdown().await.unwrap();
}
