use super::{BrowserToolCaller, BrowserToolOutput, call, definitions};
use crate::{
    BrowserToolsBroker,
    router::{OutboundFrame, SessionContext, outbound_channel},
};
use serde_json::{Value, json};
use tokio::sync::watch;

const TAB: &str = "11111111-1111-4111-8111-111111111111";

fn caller() -> BrowserToolCaller {
    BrowserToolCaller {
        agent_id: "agent-1".into(),
        cwd: Some("/repo".into()),
        workspace_id: Some("wks_workspace_a".into()),
    }
}

#[test]
fn catalog_order_and_permissions() {
    let tools = definitions();
    assert_eq!(
        tools.iter().map(|tool| tool.name).collect::<Vec<_>>(),
        [
            "browser_list_hosts",
            "browser_list_tabs",
            "browser_new_tab",
            "browser_snapshot",
            "browser_click",
            "browser_fill",
            "browser_wait",
            "browser_type",
            "browser_keypress",
            "browser_navigate",
            "browser_back",
            "browser_forward",
            "browser_reload",
            "browser_screenshot",
            "browser_upload",
            "browser_hover",
            "browser_select",
            "browser_drag",
            "browser_logs",
            "browser_evaluate",
            "browser_scroll",
            "browser_resize",
            "browser_close_tab",
        ]
    );
    for tool in tools {
        assert_eq!(tool.input_schema["type"], "object");
        assert!(tool.input_schema["properties"].is_object());
        assert!(!tool.description.is_empty());
        assert_eq!(
            !tool.writes,
            matches!(
                tool.name,
                "browser_list_hosts"
                    | "browser_list_tabs"
                    | "browser_snapshot"
                    | "browser_wait"
                    | "browser_screenshot"
                    | "browser_logs"
            )
        );
    }
}

#[tokio::test]
async fn validation_precedes_dispatch() {
    let broker = BrowserToolsBroker::default();
    for (name, args) in [
        ("browser_snapshot", json!({})),
        ("browser_snapshot", json!({"browserId":"default"})),
        ("browser_click", json!({"browserId":TAB,"ref":"@e1x"})),
        ("browser_hover", json!({"browserId":TAB,"ref":"e2"})),
        ("browser_wait", json!({"browserId":TAB})),
        (
            "browser_wait",
            json!({"browserId":TAB,"text":"done","url":"/done"}),
        ),
        (
            "browser_wait",
            json!({"browserId":TAB,"text":"done","timeoutMs":30001}),
        ),
        (
            "browser_upload",
            json!({"browserId":TAB,"ref":"@e1","filePaths":[]}),
        ),
    ] {
        let out = call(&broker, &caller(), name, args).await;
        assert!(out.is_error, "{name}");
        assert!(out.structured_content.is_null(), "{name}");
    }
    for url in [
        "file:///tmp/index.html",
        "devbox:99999",
        "dev box:8080",
        "https://%zz.example/",
    ] {
        for (name, args) in [
            ("browser_new_tab", json!({"url":url})),
            ("browser_navigate", json!({"browserId":TAB,"url":url})),
        ] {
            let out = call(&broker, &caller(), name, args).await;
            assert!(out.is_error);
            assert_eq!(out.content[0]["text"], "URL must use http/https only");
        }
    }
}

#[tokio::test]
async fn workspace_required_except_for_host_listing() {
    let broker = BrowserToolsBroker::default();
    let mut agent = caller();
    agent.workspace_id = None;
    let hosts = call(&broker, &agent, "browser_list_hosts", json!({})).await;
    assert!(!hosts.is_error);
    assert_eq!(hosts.structured_content, json!({"browserHosts":[]}));
    for (name, args) in [
        ("browser_list_tabs", json!({})),
        ("browser_new_tab", json!({})),
        ("browser_snapshot", json!({"browserId":TAB})),
    ] {
        let denied = call(&broker, &agent, name, args.clone()).await;
        assert!(denied.is_error);
        assert_eq!(denied.structured_content["error"]["code"], "browser_denied");
        assert_eq!(denied.structured_content["error"]["retryable"], false);
        assert_eq!(
            denied.structured_content["context"],
            json!({"agentId":"agent-1","cwd":"/repo"})
        );
        let missing = call(&broker, &caller(), name, args).await;
        assert!(missing.is_error);
        assert_eq!(
            missing.structured_content["error"]["code"],
            "browser_no_host"
        );
        assert_eq!(missing.structured_content["error"]["retryable"], true);
    }
}

// Exercise the actual outbound envelope and feed a simulated reply back on the same session.
async fn round_trip(
    name: &str,
    args: Value,
    expected_args: Value,
    result: Value,
) -> BrowserToolOutput {
    let broker = BrowserToolsBroker::default();
    let (_tx, rx) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(4, rx.clone());
    let ctx = SessionContext::new(1, outbound, rx);
    let command = name.strip_prefix("browser_").unwrap();
    let registration = serde_json::from_value(json!({
        "requestId":"register","hostKind":"desktop","supportedCommands":[command]
    }))
    .unwrap();
    broker.register(&ctx, registration, false).await;
    let agent = caller();
    let (out, ()) = tokio::join!(call(&broker, &agent, name, args), async {
        let Some(OutboundFrame::Text(frame)) =
            tokio::time::timeout(std::time::Duration::from_secs(3), frames.recv())
                .await
                .expect("expected browser command")
        else {
            panic!("missing request")
        };
        let frame: Value = serde_json::from_str(&frame).unwrap();
        let request = &frame["message"];
        assert_eq!(request["type"], "browser.automation.execute.request");
        assert_eq!(request["agentId"], "agent-1");
        assert_eq!(request["cwd"], "/repo");
        assert_eq!(request["workspaceId"], "wks_workspace_a");
        assert!(request.get("browserId").is_none());
        assert_eq!(
            request["command"],
            json!({"command":command,"args":expected_args})
        );
        let response = serde_json::from_value(json!({
            "requestId":request["requestId"],"ok":true,"result":result
        }))
        .unwrap();
        broker.receive(&ctx, response);
    });
    assert!(!out.is_error, "{}", out.structured_content);
    out
}

#[tokio::test]
async fn normalizes_http_urls_before_dispatch() {
    for (input, url) in [
        ("//example.com/path", "http:////example.com/path"),
        ("HTTPS://Example.com/a b", "HTTPS://Example.com/a b"),
        ("localhost:3000", "http://localhost:3000"),
        ("devbox:8080", "http://devbox:8080"),
        ("[::1]:5173", "http://[::1]:5173"),
        ("  https://example.com/x  ", "https://example.com/x"),
        ("https://example.com/x", "https://example.com/x"),
    ] {
        let out = round_trip(
            "browser_navigate",
            json!({"browserId":TAB,"url":input}),
            json!({"browserId":TAB,"url":url}),
            json!({"command":"navigate","browserId":TAB,"url":url}),
        )
        .await;
        assert_eq!(
            out.content[0]["text"],
            format!("Navigated browser to {url}.")
        );
    }
    let out = round_trip(
        "browser_new_tab",
        json!({"url":"example.com/x"}),
        json!({"url":"http://example.com/x"}),
        json!({
            "command":"new_tab","browserId":TAB,
            "workspaceId":"wks_workspace_a","url":"http://example.com/x"
        }),
    )
    .await;
    assert_eq!(
        out.structured_content["result"]["browserHost"]["canOpenTabs"],
        true
    );
}

#[tokio::test]
async fn snapshot_and_screenshot_content() {
    let args = json!({"browserId":TAB});
    let result = json!({
        "command":"snapshot","browserId":TAB,"workspaceId":"wks_workspace_a",
        "url":"https://example.com","title":"Example","format":"aria-yaml",
        "snapshot":"- button Save [ref=@e1]","truncated":false,
        "stats":{"nodeCount":1,"refCount":1,"textLength":23}
    });
    let out = round_trip(
        "browser_snapshot",
        args.clone(),
        args.clone(),
        result.clone(),
    )
    .await;
    assert_eq!(
        out.structured_content,
        json!({"ok":true,"result":result,
            "context":{"agentId":"agent-1","cwd":"/repo","workspaceId":"wks_workspace_a","browserId":TAB}
        })
    );
    assert_eq!(
        out.content[0]["text"],
        "Snapshot captured 1 node with 1 ref.\nTitle: Example\nURL: https://example.com\n\n- button Save [ref=@e1]"
    );
    let out = round_trip(
        "browser_screenshot",
        args,
        json!({"browserId":TAB,"fullPage":false}),
        json!({
            "command":"screenshot","browserId":TAB,"mimeType":"image/png",
            "dataBase64":"iVBORw0KGgo=","width":800,"height":600
        }),
    )
    .await;
    assert_eq!(
        out.content,
        vec![
            json!({"type":"text","text":"Captured browser screenshot (800x600)."}),
            json!({"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"})
        ]
    );
    assert_eq!(
        out.structured_content["result"],
        json!({"command":"screenshot","browserId":TAB,"mimeType":"image/png","width":800,"height":600})
    );
}
