use crate::paseo_tools::Fixture;
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test]
async fn terminal_tools_lifecycle() {
    let mut f = Fixture::new(None).await;
    let caller = f.create_agent().await;
    let initial = f.call_tool(&caller, "list_terminals", json!({})).await;
    assert_eq!(initial["isError"], false, "{initial}");
    assert_eq!(initial["structuredContent"]["terminals"], json!([]));

    let created = f
        .call_tool(
            &caller,
            "create_terminal",
            json!({"name": "mcp-shell", "command": "/bin/sh", "rows": 24, "cols": 80}),
        )
        .await;
    assert_eq!(created["isError"], false, "{created}");
    let terminal = &created["structuredContent"]["terminal"];
    let id = terminal["id"].as_str().unwrap().to_owned();
    assert_eq!(terminal["name"], "mcp-shell");

    let listed = f.call_tool(&caller, "list_terminals", json!({})).await;
    assert_eq!(listed["isError"], false, "{listed}");
    let terminals = listed["structuredContent"]["terminals"].as_array().unwrap();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0]["id"], id);

    let sent = f
        .call_tool(
            &caller,
            "send_terminal_keys",
            json!({"terminalId": id, "keys": "echo mcp-ok", "submit": true}),
        )
        .await;
    assert_eq!(sent["isError"], false, "{sent}");
    assert_eq!(sent["structuredContent"]["sent"], true);

    let captured = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = f
                .call_tool(
                    &caller,
                    "capture_terminal",
                    json!({"terminalId": id}),
                )
                .await;
            assert_eq!(reply["isError"], false, "{reply}");
            let content = reply["structuredContent"]["content"].as_str().unwrap();
            if content.contains("mcp-ok") {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("terminal output should contain echoed marker");
    assert!(captured["structuredContent"]["totalLines"].as_u64().unwrap() > 0);

    let killed = f
        .call_tool(&caller, "kill_terminal", json!({"terminalId": id}))
        .await;
    assert_eq!(killed["isError"], false, "{killed}");
    assert_eq!(killed["structuredContent"]["killed"], true);

    let after = f.call_tool(&caller, "list_terminals", json!({})).await;
    assert_eq!(after["structuredContent"]["terminals"], json!([]));

    let missing = f
        .call_tool(&caller, "capture_terminal", json!({"terminalId": id}))
        .await;
    assert_eq!(missing["isError"], Value::Bool(true), "{missing}");
}
