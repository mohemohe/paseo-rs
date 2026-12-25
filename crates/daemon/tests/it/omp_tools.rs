//! Oh My Pi agents use Paseo's tools through the daemon.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};

use crate::workspace_rpc::{Client, start};

/// Calls `list_agents` for each prompt.
const OMP: &str = r#"#!/usr/bin/env python3
import json, sys

def send(value):
    print(json.dumps(value), flush=True)

send({"type": "ready", "protocolVersion": 2})
names = []
for line in sys.stdin:
    message = json.loads(line)
    kind, data = message["type"], {}
    if kind == "host_tool_result":
        send({"type": "tool_execution_end", "toolCallId": "c", "toolName": "list_agents", "result": message["result"]})
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
        continue
    if kind == "negotiate_protocol":
        data = {"protocolVersion": 2}
    elif kind == "get_state":
        data = {"sessionId": "omp-1", "isStreaming": False}
    elif kind == "set_host_tools":
        names = [tool["name"] for tool in message["tools"]]
        data = {"toolNames": names}
    elif kind == "set_fast_mode":
        send({"id": message["id"], "type": "response", "command": kind, "success": False, "error": "no fast mode here"})
        continue
    send({"id": message["id"], "type": "response", "command": kind, "success": True, "data": data})
    if kind == "prompt" and "list_agents" in names:
        send({"type": "agent_start"})
        send({"type": "tool_execution_start", "toolCallId": "c", "toolName": "list_agents", "args": {}})
        send({"type": "host_tool_call", "id": "h", "toolCallId": "c", "toolName": "list_agents", "arguments": {}})
"#;

#[tokio::test]
async fn an_omp_agent_calls_the_tools_of_its_daemon() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let omp = root.join("fake-omp");
    fs::write(&omp, OMP).unwrap();
    fs::set_permissions(&omp, fs::Permissions::from_mode(0o755)).unwrap();
    let config = json!({"agents":{"providers":{"omp":{"enabled":true,"command":[omp]}}}});
    fs::write(root.join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({"type":"create_agent_request","config":{"provider":"omp","cwd":root}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let id = &created["agentId"];
    client
        .request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    let ack = client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"Who is there?"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
    let mut output = Value::Null;
    loop {
        let event = client.event("agent_stream").await["event"].clone();
        if event["item"]["status"] == "completed" {
            output = event["item"]["detail"]["output"].clone();
        }
        if event["type"] == "turn_completed" {
            break;
        }
    }
    let output = output.as_str().unwrap();
    assert!(output.contains(id.as_str().unwrap()), "{output}");

    // What it cannot switch does not look switched.
    let options = json!({"options":{"fast_mode":true}});
    let applied = client
        .request(
            json!({"type":"agent.config.apply.request","agentId":id,"config":options}),
            "agent.config.apply.response",
        )
        .await;
    assert_eq!(applied["accepted"], false, "{applied}");
    let error = applied["error"].as_str().unwrap();
    assert!(error.contains("no fast mode here"), "{applied}");
    daemon.shutdown().await.unwrap();
}
