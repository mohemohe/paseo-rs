use crate::fake_claude;
use paseo_agent::{ClaudeAgentSession, ClaudeCliLauncher, ClaudeSessionOptions, SdkMcpHandler};
use paseo_protocol::AgentStreamEvent;
use serde_json::{Value, json};
use std::{pin::Pin, sync::Arc, time::Duration};

struct Echo;
impl SdkMcpHandler for Echo {
    fn server_name(&self) -> &str {
        "paseo"
    }
    fn handle(&self, message: Value) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>> {
        Box::pin(async move {
            let result = match message["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"protocolVersion":message["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"paseo","version":"1"}})
                }
                "notifications/initialized" => return None,
                "tools/list" => {
                    json!({"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object"}}]})
                }
                "tools/call" => {
                    assert_eq!(
                        message["params"],
                        json!({"name":"echo","arguments":{"value":42}})
                    );
                    json!({"content":[{"type":"text","text":"echoed 42"}],"isError":false})
                }
                _ => panic!("{message}"),
            };
            Some(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
        })
    }
}

#[tokio::test]
async fn lists_and_calls_sdk_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = ClaudeSessionOptions {
        cwd: dir.path().into(),
        include_partial_messages: true,
        ..Default::default()
    };
    options
        .env
        .insert("PASEO_FAKE_CLAUDE_SCRIPT".into(), "mcp".into());
    let spec = ClaudeCliLauncher::new(fake_claude::find().unwrap())
        .build_spec(&options)
        .unwrap();
    let mut session = ClaudeAgentSession::start_with_sdk_mcp(spec, Some(Arc::new(Echo)))
        .await
        .unwrap();
    session
        .send_prompt(r#"mcp:paseo:echo {"value":42}"#)
        .await
        .unwrap();
    let mut events = String::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
            .await
            .unwrap()
            .unwrap();
        events.push_str(&serde_json::to_string(&event).unwrap());
        if matches!(event, AgentStreamEvent::TurnCompleted { .. }) {
            break;
        }
    }
    assert!(
        events.contains("mcp__paseo__echo") && events.contains("echoed 42"),
        "{events}"
    );
    session.close().await.unwrap();
}
