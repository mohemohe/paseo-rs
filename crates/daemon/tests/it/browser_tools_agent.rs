use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use serde_json::{Value, json};

#[tokio::test]
async fn enabled_browser_navigation() {
    run(true).await;
}

#[tokio::test]
async fn disabled_by_default() {
    run(false).await;
}

async fn run(enabled: bool) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut config =
        json!({"agents":{"providers":{"claude":{"command":[fake_claude::find().unwrap()]}}}});
    if enabled {
        config["daemon"]["tools"] = json!({"enabled":true,"groups":{"browser":true}});
    }
    std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let mut host = Client::connect(&daemon, None).await;
    host.request(
        json!({
            "type":"browser.host.register.request","hostKind":"desktop","label":"Test",
            "instanceId":uuid::Uuid::new_v4().to_string(),"supportedCommands":["navigate"]
        }),
        "browser.host.register.response",
    )
    .await;
    let args =
        json!({"browserId":"11111111-1111-4111-8111-111111111111","url":"https://example.com/x"});
    let record = home.path().join("record");
    let created = client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":cwd.path()},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let sent = client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":created["agent"]["id"],
                "text":format!("mcp:paseo:browser_navigate {args}")
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let stdin = std::fs::read_to_string(record.join("stdin.jsonl")).unwrap();
    let init: Value = serde_json::from_str(stdin.lines().next().unwrap()).unwrap();
    let request = &init["request"];
    assert_eq!(request["subtype"], "initialize");
    if enabled {
        assert_eq!(request["sdkMcpServers"], json!(["paseo"]));
        let execute = loop {
            let msg = host.next().await;
            if msg["type"] == "browser.automation.execute.request" {
                break msg;
            }
        };
        assert_eq!(execute["agentId"], created["agent"]["id"]);
        assert_eq!(execute["cwd"], created["agent"]["cwd"]);
        assert!(execute["workspaceId"].is_string());
        assert_eq!(
            execute["command"],
            json!({"command":"navigate","args":args})
        );
        host.send_session(json!({"type":"browser.automation.execute.response","payload":{
            "requestId":execute["requestId"],"ok":true,"result":{"command":"navigate","browserId":args["browserId"],"url":args["url"]}
        }})).await;
    } else {
        assert!(request.get("sdkMcpServers").is_none() && request.get("mcpServers").is_none());
    }
    let mut returned = false;
    loop {
        let stream = client.event("agent_stream").await;
        returned |= stream
            .to_string()
            .contains("Navigated browser to https://example.com/x.");
        if stream["event"]["type"] == "turn_completed" {
            break;
        }
    }
    assert_eq!(returned, enabled);
    if enabled {
        let frames = std::fs::read_to_string(record.join("stdin.jsonl")).unwrap();
        let listed = frames.lines().any(|line| {
            let frame: Value = serde_json::from_str(line).unwrap();
            frame
                .pointer("/response/response/mcp_response/result/tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| {
                    tools.iter().any(|tool| {
                        tool["name"] == "browser_navigate" && tool["inputSchema"].is_object()
                    })
                })
        });
        assert!(listed, "browser_navigate missing from tools/list");
    }
    daemon.shutdown().await.unwrap();
}
