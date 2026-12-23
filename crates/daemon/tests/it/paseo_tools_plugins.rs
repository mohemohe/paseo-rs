use crate::paseo_tools::Fixture;
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const SOURCE: &str = r#"
import { z } from "zod";
import { defineAgentTool } from "@getpaseo/plugin/server";
export default function contribute(server) {
    server.addHook("agent.open.before", async ({ request }) => {
        const echo = defineAgentTool({
            name: "echo_note", title: "Echo note", description: "Echo a note.",
            input: z.object({ note: z.string().min(1).describe("Note") }),
            async execute({ note }, { agent }) {
                if (note === "null") return { structuredContent: null };
                if (note === "both") return { text: "shown", structuredContent: null };
                if (note === "text") return { text: "null" };
                if (note === "structured") return { structuredContent: { notes: [note] } };
                return {
                    text: "note=" + note + " cwd=" + agent.cwd,
                    structuredContent: { note, agentId: agent.id, reason: request.reason }
                };
            }
        });
        return { ...request, tools: [...request.tools, echo] };
    });
    return () => {};
}
"#;

/// `SOURCE` with further tools of the given names.
fn with_tools(names: &str) -> String {
    SOURCE.replace(
        "request.tools, echo]",
        &format!(
            r#"request.tools, echo, ...{names}.map(name => defineAgentTool({{ ...echo, name }}))]"#
        ),
    )
}

async fn installed() -> Fixture {
    let mut f = Fixture::new(Some(json!({"version":1, "pluginsEnabled":true}))).await;
    install(&mut f, "agent-test", SOURCE).await;
    f
}

async fn install(f: &mut Fixture, id: &str, code: &str) {
    let source = f.home.path().join(id);
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("paseo-plugin.json"),
        json!({"id":id,"requirements":{"paseo":">=0.8.0"}}).to_string(),
    )
    .unwrap();
    fs::write(source.join("index.server.ts"), code).unwrap();
    let reply = f
        .client
        .request(
            json!({"type":"plugin.directory.install.request","path":source}),
            "plugin.directory.install.response",
        )
        .await;
    assert_eq!(reply["plugin"]["status"], "running", "{reply}");
}

async fn http_lists_echo(f: &Fixture, query: &str) -> bool {
    http_tools(f, query).await.iter().any(|t| t == "echo_note")
}

async fn http_tools(f: &Fixture, query: &str) -> Vec<String> {
    let addr = f.daemon.local_addr();
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let request = format!(
        "POST /mcp/agents{query} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut response = String::new();
    timeout(Duration::from_secs(10), async {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        socket.read_to_string(&mut response).await.unwrap();
    })
    .await
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let rpc: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    rpc["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The next message starts the provider again, which reports what the plugins got wrong.
async fn reports(f: &mut Fixture, id: &str, expected: &str) {
    let sent = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"go on"}),
            "send_agent_message_response",
        )
        .await;
    let error = sent["error"].as_str().unwrap_or_default();
    assert!(error.contains(expected), "{sent}");
}

#[tokio::test]
async fn launch_discovery_execution_and_http_scope() {
    let mut f = installed().await;
    let id = f.create_agent().await;
    let tools = f.tools_list_for(&id);
    assert_eq!(
        tools.last().unwrap(),
        &json!({
            "name":"echo_note", "title":"Echo note", "description":"Echo a note.",
            "inputSchema":{
                "$schema":"http://json-schema.org/draft-07/schema#",
                "type":"object","required":["note"],
                "properties":{"note":{"type":"string","minLength":1,"description":"Note"}}
            }
        })
    );
    assert_eq!(
        tools.iter().filter(|t| t["name"] == "list_agents").count(),
        1
    );
    let agents = f.call_tool(&id, "list_agents", json!({})).await;
    assert!(agents["structuredContent"]["agents"].is_array(), "{agents}");

    let echo = f.call_tool(&id, "echo_note", json!({"note":"hello"})).await;
    assert_eq!(
        echo["content"],
        json!([{"type":"text","text":format!("note=hello cwd={}",f.cwd.path().display())}])
    );
    assert_eq!(
        echo["structuredContent"],
        json!({"note":"hello","agentId":id,"reason":"create"})
    );
    let invalid = f.call_tool(&id, "echo_note", json!({"note":""})).await;
    assert_eq!(invalid["isError"], true, "{invalid}");
    let structured = f
        .call_tool(&id, "echo_note", json!({"note":"structured"}))
        .await;
    assert_eq!(
        structured["content"][0]["text"],
        "notes_count=1\n\n{\"notes\":[\"structured\"]}"
    );
    for (note, text, structured) in [
        ("null", "null", Some(Value::Null)),
        ("both", "shown", Some(Value::Null)),
        ("text", "null", None),
    ] {
        let reply = f.call_tool(&id, "echo_note", json!({"note":note})).await;
        assert_eq!(reply["content"][0]["text"], text, "{reply}");
        assert_eq!(
            reply.get("structuredContent"),
            structured.as_ref(),
            "{reply}"
        );
    }
    assert!(http_lists_echo(&f, &format!("?callerAgentId={id}")).await);
    assert!(!http_lists_echo(&f, "").await);
    f.shutdown().await;
}

#[tokio::test]
async fn a_tool_named_like_a_paseo_tool_fails_the_launch() {
    let mut f = Fixture::new(Some(json!({"version":1, "pluginsEnabled":true}))).await;
    install(&mut f, "agent-test", &with_tools(r#"["speak"]"#)).await;
    let request = json!({"type":"agent.create.request",
        "config":{"provider":"claude","cwd":f.cwd.path()}});
    let reply = f.client.request(request, "agent.create.response").await;
    assert!(
        reply["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Agent tool speak from plugin agent-test collides with Paseo tool speak"),
        "{reply}"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn a_running_agent_gets_no_tools_of_a_plugin_with_a_reserved_one() {
    let mut f = Fixture::new(Some(json!({"version":1, "pluginsEnabled":true}))).await;
    install(&mut f, "agent-test", &with_tools(r#"["list_agents"]"#)).await;
    let id = f.id.clone();
    let names = http_tools(&f, &format!("?callerAgentId={id}")).await;
    assert!(names.iter().all(|name| name != "echo_note"));
    assert_eq!(
        names.iter().filter(|name| *name == "list_agents").count(),
        1
    );
    reports(&mut f, &id, "collides with Paseo tool list_agents").await;
    f.shutdown().await;
}

#[tokio::test]
async fn live_reopen_reports_refresh() {
    let mut f = installed().await;
    let id = f.create_agent().await;
    let reply = f
        .client
        .request(
            json!({"type":"refresh_agent_request","agentId":id}),
            "status",
        )
        .await;
    assert_eq!(reply["status"], "agent_refreshed", "{reply}");
    let echo = f.call_tool(&id, "echo_note", json!({"note":"hello"})).await;
    assert_eq!(echo["structuredContent"]["reason"], "refresh", "{echo}");
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_and_policy() {
    let mut f = Fixture::new(Some(json!({"version":1,"pluginsEnabled":true}))).await;
    install(&mut f, "agent-test", SOURCE).await;
    let id = f.id.clone();
    assert!(!f.tools_list_names().iter().any(|t| t == "echo_note"));
    let echo = f.call_tool(&id, "echo_note", json!({"note":"hello"})).await;
    assert_eq!(echo["structuredContent"]["reason"], "refresh", "{echo}");
    assert!(f.relist_tools(&id).await.iter().any(|t| t == "echo_note"));

    f.set_config(json!({"tools":{"groups":{
        "orchestration":false,"schedules":false,"changeRequests":false
    }}}))
    .await;
    let plugin_only = f.create_agent().await;
    let tools = f.tools_list_for(&plugin_only);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "echo_note");

    f.set_config(json!({"providers":{"claude":{"paseoTools":{"disabledTools":["echo_note"]}}}}))
        .await;
    assert!(f.relist_tools(&id).await.is_empty());
    assert_eq!(
        f.call_tool(&id, "echo_note", json!({"note":"hidden"}))
            .await["code"],
        -32602
    );
    f.set_config(json!({"providers":{"claude":{"paseoTools":{"disabledTools":[]}}}}))
        .await;
    assert_eq!(f.relist_tools(&id).await, ["echo_note"]);
    let reply = f
        .client
        .request(
            json!({"type":"plugin.disable.request","pluginId":"agent-test"}),
            "plugin.disable.response",
        )
        .await;
    assert_eq!(reply["plugin"]["enabled"], false, "{reply}");
    assert!(f.relist_tools(&id).await.is_empty());
    assert_eq!(
        f.call_tool(&id, "echo_note", json!({"note":"gone"})).await["code"],
        -32602
    );
    f.shutdown().await;
}

#[tokio::test]
async fn refresh_keeps_live_owner() {
    let mut f = installed().await;
    let id = f.create_agent().await;
    let other = with_tools(r#"["extra_note"]"#).replace("note=", "other=");
    install(&mut f, "aaa-test", &other).await;
    let names = http_tools(&f, &format!("?callerAgentId={id}")).await;
    assert!(names.iter().all(|name| name != "extra_note"));
    assert!(names.iter().any(|name| name == "echo_note"));
    reports(&mut f, &id, "echo_note from plugin agent-test collides").await;
    f.shutdown().await;
}

#[tokio::test]
async fn first_plugin_after_empty_launch() {
    let mut f = Fixture::new(Some(json!({"version":1,"pluginsEnabled":true,
        "daemon":{"tools":{"groups":{"orchestration":false,"schedules":false,"changeRequests":false}}}
    }))).await;
    let id = f.id.clone();
    assert!(f.tools_list_names().is_empty());
    install(&mut f, "agent-test", SOURCE).await;
    assert_eq!(f.relist_tools(&id).await, ["echo_note"]);
    f.shutdown().await;
}

#[tokio::test]
async fn kill_detaches_http_tools_until_resume() {
    let mut f = installed().await;
    let id = f.create_agent().await;
    let query = format!("?callerAgentId={id}");
    assert!(http_lists_echo(&f, &query).await);
    let killed = f
        .call_tool(&f.id.clone(), "kill_agent", json!({"agentId":id}))
        .await;
    assert_eq!(killed["structuredContent"]["success"], true, "{killed}");
    assert!(!http_lists_echo(&f, &query).await);
    let sent = f
        .client
        .request(
            json!({
                "type":"send_agent_message_request","agentId":id,"text":"resume"
            }),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    assert!(http_lists_echo(&f, &query).await);
    let echo = f.call_tool(&id, "echo_note", json!({"note":"hello"})).await;
    assert_eq!(echo["structuredContent"]["reason"], "resume", "{echo}");
    f.shutdown().await;
}
