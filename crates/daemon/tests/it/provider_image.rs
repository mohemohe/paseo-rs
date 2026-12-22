use crate::{
    base64::base64_decode_lenient,
    fake_claude,
    workspace_rpc::{Client, start},
};
use serde_json::{Value, json};
use std::fs;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const FILENAME: &str = "b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640.png";

fn screenshot_pair(items: &[Value]) -> &[Value] {
    let index = items
        .iter()
        .position(|item| item["type"] == "tool_call" && item["status"] == "completed")
        .unwrap_or_else(|| panic!("missing completed screenshot: {items:?}"));
    let pair = &items[index..index + 2];
    assert_eq!(
        pair[0]["detail"]["output"],
        json!({"output":"Captured browser screenshot (1x1).[image]"})
    );
    assert!(!pair[0].to_string().contains(PNG));
    assert_eq!(pair[1]["type"], "assistant_message");
    pair
}

#[tokio::test]
async fn screenshot_is_materialized_and_persisted_after_the_tool_call() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let config = json!({
        "agents":{"providers":{"claude":{"command":[fake_claude::find().unwrap()]}}},
        "daemon":{"tools":{"enabled":true,"groups":{"browser":true}}}
    });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let mut host = Client::connect(&daemon, None).await;
    host.request(
        json!({
            "type":"browser.host.register.request","hostKind":"desktop","label":"Test",
            "instanceId":uuid::Uuid::new_v4().to_string(),"supportedCommands":["screenshot"]
        }),
        "browser.host.register.response",
    )
    .await;
    let created = client.request(json!({
        "type":"agent.create.request","config":{"provider":"claude","cwd":cwd.path()},
        "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","PASEO_FAKE_CLAUDE_RECORD_DIR":home.path().join("record")}
    }),"agent.create.response").await;
    let agent = &created["agent"]["id"];
    assert!(agent.is_string(), "{created}");
    let browser = "11111111-1111-4111-8111-111111111111";
    let args = json!({"browserId":browser});
    let sent = client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":agent,
                "text":format!("mcp:paseo:browser_screenshot {args}")
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let execute = loop {
        let msg = host.next().await;
        if msg["type"] == "browser.automation.execute.request" {
            break msg;
        }
    };
    assert_eq!(execute["command"]["command"], "screenshot");
    host.send_session(
        json!({"type":"browser.automation.execute.response","payload":{
            "requestId":execute["requestId"],"ok":true,"result":{
                "command":"screenshot","browserId":browser,"mimeType":"image/png",
                "dataBase64":PNG,"width":1,"height":1
            }
        }}),
    )
    .await;

    let mut live = Vec::new();
    loop {
        let stream = client.event("agent_stream").await;
        let event = &stream["event"];
        if event["type"] == "turn_completed" {
            break;
        }
        if let Some(item) = event.get("item") {
            live.push(item.clone());
        }
    }
    let pair = screenshot_pair(&live);
    let path = home.path().join("paseo-attachments").join(FILENAME);
    assert_eq!(fs::read(&path).unwrap(), base64_decode_lenient(PNG));
    let path = path.to_str().unwrap().replace('\\', "/");
    let path = path.trim_start_matches('/');
    assert_eq!(pair[1]["text"], format!("\n\n![Image](file:///{path})\n\n"));

    let timeline = client
        .request(
            json!({
                "type":"fetch_agent_timeline_request","agentId":agent,
                "direction":"tail","projection":"projected"
            }),
            "fetch_agent_timeline_response",
        )
        .await;
    let stored: Vec<_> = timeline["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["item"].clone())
        .collect();
    assert_eq!(screenshot_pair(&stored), pair);
    daemon.shutdown().await.unwrap();
}
