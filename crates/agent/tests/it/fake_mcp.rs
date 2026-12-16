use crate::fake_claude;
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);

struct Host {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    dir: tempfile::TempDir,
    partial: bool,
}

impl Host {
    async fn start(mut request: Value, partial: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(fake_claude::find().expect("build fake Claude"))
            .args([
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--permission-prompt-tool=stdio",
                "--include-partial-messages",
            ])
            .env("PASEO_FAKE_CLAUDE_SCRIPT", "mcp")
            .env("PASEO_FAKE_CLAUDE_RECORD_DIR", dir.path())
            .env("PASEO_FAKE_CLAUDE_PARTIAL", if partial { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut host = Self {
            child,
            lines,
            dir,
            partial,
        };
        request["subtype"] = json!("initialize");
        host.send(json!({"type":"control_request","request_id":"init","request":request}))
            .await;
        let ack = host.read("control_response").await;
        assert_eq!(ack["response"]["request_id"], "init");
        assert_eq!(ack["response"]["subtype"], "success");
        assert_eq!(ack["response"]["response"]["mcp_servers_applied"], true);
        host
    }

    async fn send(&mut self, frame: Value) {
        let line = format!("{frame}\n");
        timeout(
            WAIT,
            self.child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(line.as_bytes()),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn prompt(&mut self, uuid: &str, content: Value) {
        self.send(json!({"type":"user","uuid":uuid,"message":{"role":"user","content":content}}))
            .await;
    }

    async fn read(&mut self, kind: &str) -> Value {
        let line = timeout(WAIT, self.lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("unexpected EOF");
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], kind, "{frame}");
        frame
    }

    async fn request(&mut self, server: &str, method: &str) -> Value {
        let frame = self.read("control_request").await;
        let request = &frame["request"];
        assert_eq!(request["subtype"], "mcp_message");
        assert_eq!(request["server_name"], server);
        let rpc = &request["message"];
        assert_eq!(rpc["jsonrpc"], "2.0");
        assert_eq!(rpc["method"], method);
        assert!(frame["request_id"].is_string());
        if method == "notifications/initialized" {
            assert!(rpc.get("id").is_none());
        } else {
            assert!(rpc["id"].is_number());
            assert_ne!(frame["request_id"], rpc["id"]);
        }
        frame
    }

    async fn discover(&mut self, server: &str) {
        let init = self.request(server, "initialize").await;
        let version = &init["request"]["message"]["params"]["protocolVersion"];
        assert!(version.is_string());
        self.send(reply(
            &init,
            json!({"result":{
                "protocolVersion":version,"capabilities":{"tools":{}},
                "serverInfo":{"name":server,"version":"1"}
            }}),
        ))
        .await;
        let notification = self.request(server, "notifications/initialized").await;
        self.send(reply(&notification, json!({"result":{}}))).await;
        let list = self.request(server, "tools/list").await;
        self.send(reply(&list, json!({"result":{"tools":[{
            "name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}
        }]}}))).await;
    }

    async fn call(&mut self, server: &str, tool: &str) -> (Value, Value) {
        if self.partial {
            for kind in [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
            ] {
                let frame = self.read("stream_event").await;
                assert_eq!(frame["event"]["type"], kind);
                if kind == "content_block_delta" {
                    let delta = &frame["event"]["delta"];
                    assert_eq!(delta["type"], "input_json_delta");
                    assert_eq!(
                        serde_json::from_str::<Value>(delta["partial_json"].as_str().unwrap())
                            .unwrap(),
                        json!({"text":"hello"})
                    );
                }
            }
        }
        let assistant = self.read("assistant").await;
        let block = &assistant["message"]["content"][0];
        assert_eq!(block["type"], "tool_use");
        assert_eq!(block["name"], format!("mcp__{server}__{tool}"));
        assert_eq!(block["input"], json!({"text":"hello"}));
        assert!(block["id"].is_string());
        let call = self.request(server, "tools/call").await;
        assert_eq!(
            call["request"]["message"]["params"],
            json!({"name":tool,"arguments":block["input"]})
        );
        (call, block["id"].clone())
    }

    async fn result(&mut self, id: Value, error: bool) -> Value {
        let user = self.read("user").await;
        let block = &user["message"]["content"][0];
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], id);
        assert_eq!(block["is_error"], error);
        block["content"].clone()
    }

    async fn continuation(&mut self, uuid: &str) {
        let mut text = false;
        loop {
            let line = timeout(WAIT, self.lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            match frame["type"].as_str() {
                Some("stream_event") if self.partial => {}
                Some("assistant") => {
                    let block = &frame["message"]["content"][0];
                    text |= block["type"] == "text"
                        && block["text"].as_str().is_some_and(|s| !s.is_empty());
                }
                Some("result") => {
                    assert!(text);
                    assert_eq!(frame["user_message_uuid"], uuid);
                    assert_eq!(frame["subtype"], "success");
                    return;
                }
                _ => panic!("unexpected frame {frame}"),
            }
        }
    }

    async fn finish(mut self) {
        drop(self.child.stdin.take());
        assert_eq!(
            timeout(WAIT, self.lines.next_line())
                .await
                .unwrap()
                .unwrap(),
            None
        );
        assert!(
            timeout(WAIT, self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

fn reply(request: &Value, mut rpc: Value) -> Value {
    rpc["jsonrpc"] = json!("2.0");
    if let Some(id) = request["request"]["message"].get("id") {
        rpc["id"] = id.clone();
    }
    json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"],"response":{"mcp_response":rpc}}})
}

async fn echo(partial: bool) {
    let mut host = Host::start(json!({"mcpServers":{"demo":{"type":"sdk"}}}), partial).await;
    host.discover("demo").await;
    host.prompt(
        "one",
        json!([{"type":"text","text":r#"mcp:demo:echo {"text":"hello"}"#}]),
    )
    .await;
    let init = host.read("system").await;
    assert_eq!(init["subtype"], "init");
    assert_eq!(
        init["mcp_servers"],
        json!([{"name":"demo","status":"connected"}])
    );
    assert!(
        init["tools"]
            .as_array()
            .unwrap()
            .contains(&json!("mcp__demo__echo"))
    );
    let (call, id) = host.call("demo", "echo").await;
    let text = &call["request"]["message"]["params"]["arguments"]["text"];
    let content = json!([{"type":"text","text":text}]);
    let response = reply(&call, json!({"result":{"content":content,"isError":false}}));
    let mut wrong = reply(&call, json!({"error":{"code":-1,"message":"wrong"}}));
    wrong["response"]["response"]["mcp_response"]["id"] = json!("wrong");
    host.send(wrong).await;
    let mut unknown = reply(&call, json!({"error":{"code":-1,"message":"unknown"}}));
    unknown["response"]["request_id"] = json!("unknown");
    host.send(unknown).await;
    host.send(response.clone()).await;
    assert_eq!(host.result(id, false).await, content);
    host.send(response.clone()).await;
    host.continuation("one").await;
    let log = std::fs::read_to_string(host.dir.path().join("stdin.jsonl")).unwrap();
    assert!(
        log.lines()
            .any(|line| serde_json::from_str::<Value>(line).unwrap() == response)
    );
    host.finish().await;
}

#[tokio::test]
async fn echo_round_trip() {
    echo(true).await;
}

#[tokio::test]
async fn echo_without_partial_messages() {
    echo(false).await;
}

#[tokio::test]
async fn discovery_deduplicates_sorts_and_holds_prompts_in_order() {
    let mut host = Host::start(
        json!({
            "mcpServers":{"z":{"type":"sdk"},"local":{"type":"stdio"},"remote":{"type":"sse"}},
            "sdkMcpServers":["z",{"name":"a"}]
        }),
        false,
    )
    .await;
    host.prompt("one", json!("first")).await;
    host.prompt("two", json!("second")).await;
    host.discover("a").await;
    host.discover("z").await;
    for uuid in ["one", "two"] {
        let init = host.read("system").await;
        assert_eq!(
            init["mcp_servers"],
            json!([{"name":"a","status":"connected"},{"name":"z","status":"connected"}])
        );
        for name in ["mcp__a__echo", "mcp__z__echo"] {
            assert!(init["tools"].as_array().unwrap().contains(&json!(name)));
        }
        host.continuation(uuid).await;
    }
    host.finish().await;
}

#[tokio::test]
async fn http_only_does_not_send_mcp_messages() {
    let mut host = Host::start(
        json!({"mcpServers":{"paseo":{"type":"http","url":"http://127.0.0.1:1/mcp/agents"}}}),
        false,
    )
    .await;
    host.prompt("one", json!("hello")).await;
    assert_eq!(host.read("system").await["mcp_servers"], json!([]));
    host.continuation("one").await;
    host.finish().await;
}

async fn pending(tool: &str) -> (Host, Value, Value) {
    let mut host = Host::start(json!({"sdkMcpServers":["demo"]}), false).await;
    host.discover("demo").await;
    host.prompt(
        "one",
        json!(format!(r#"mcp:demo:{tool} {{"text":"hello"}}"#)),
    )
    .await;
    host.read("system").await;
    let (call, id) = host.call("demo", tool).await;
    (host, call, id)
}

#[tokio::test]
async fn unknown_tool_rpc_error() {
    let (mut host, call, id) = pending("missing").await;
    host.send(reply(
        &call,
        json!({"error":{"code":-32602,"message":"unknown tool missing"}}),
    ))
    .await;
    assert!(
        host.result(id, true)
            .await
            .to_string()
            .contains("unknown tool missing")
    );
    host.continuation("one").await;
    host.finish().await;
}

#[tokio::test]
async fn tool_error_preserves_content() {
    let (mut host, call, id) = pending("echo").await;
    let content = json!([{"type":"text","text":"echo failed"}]);
    host.send(reply(
        &call,
        json!({"result":{"content":content,"isError":true}}),
    ))
    .await;
    assert_eq!(host.result(id, true).await, content);
    host.continuation("one").await;
    host.finish().await;
}

#[tokio::test]
async fn control_error_becomes_tool_error() {
    let (mut host, call, id) = pending("echo").await;
    host.send(json!({"type":"control_response","response":{"subtype":"error","request_id":call["request_id"],"error":"host failed"}})).await;
    assert!(
        host.result(id, true)
            .await
            .to_string()
            .contains("host failed")
    );
    host.continuation("one").await;
    host.finish().await;
}

#[tokio::test]
async fn interrupted_call_ignores_late_reply() {
    let (mut host, call, _) = pending("echo").await;
    host.prompt("queued-a", json!("cancel me")).await;
    host.prompt("queued-b", json!("cancel me too")).await;
    host.send(
        json!({"type":"control_request","request_id":"stop","request":{"subtype":"interrupt","cancel_queued":true}}),
    )
    .await;
    let receipt = host.read("control_response").await;
    assert_eq!(receipt["response"]["request_id"], "stop");
    assert_eq!(receipt["response"]["response"]["still_queued"], json!([]));
    assert_eq!(
        receipt["response"]["response"]["cancelled"],
        json!(["queued-a", "queued-b"])
    );
    assert_eq!(host.read("result").await["is_error"], true);
    host.send(reply(&call, json!({"result":{"content":[]}})))
        .await;
    host.prompt("two", json!("still here")).await;
    host.read("system").await;
    host.continuation("two").await;
    host.finish().await;
}

#[tokio::test]
async fn interrupted_call_reports_and_runs_retained_prompts_in_order() {
    let (mut host, _, _) = pending("echo").await;
    host.prompt("queued-a", json!("first")).await;
    host.prompt("queued-b", json!("second")).await;
    host.send(
        json!({"type":"control_request","request_id":"stop","request":{"subtype":"interrupt","cancel_queued":false}}),
    )
    .await;
    let receipt = host.read("control_response").await;
    assert_eq!(receipt["response"]["request_id"], "stop");
    assert_eq!(
        receipt["response"]["response"]["still_queued"],
        json!(["queued-a", "queued-b"])
    );
    let result = host.read("result").await;
    assert_eq!(result["user_message_uuid"], "one");
    assert_eq!(result["is_error"], true);
    for uuid in ["queued-a", "queued-b"] {
        host.read("system").await;
        host.continuation(uuid).await;
    }
    host.finish().await;
}
