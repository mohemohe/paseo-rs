//! Plugin server handlers using the daemon-backed Paseo agent APIs.
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::sleep;

async fn create_agent(client: &mut Client, dir: &std::path::Path) -> Value {
    let created = client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":dir,"model":"claude-sonnet-4-5"},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"permission-allow"}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"].clone()
}

async fn invoke(client: &mut Client, method: &str, input: Value) -> Value {
    let reply = client
        .request(
            json!({
                "type":"plugin.rpc.invoke.request",
                "pluginId":"paseo-api",
                "method":method,
                "input":input
            }),
            "plugin.rpc.invoke.response",
        )
        .await;
    reply["output"].clone()
}

async fn permission_request(client: &mut Client) -> Value {
    loop {
        let event = client.event("agent_permission_request").await;
        if event["request"]["id"].is_string() {
            return event;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_handler_refetches_sends_and_responds_to_permission() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        home.path().join("config.json"),
        json!({
            "version":1, "pluginsEnabled":true,
            "agents":{"providers":{"claude":{"command":[fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.path().join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        source.path().join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const send = defineRpc({
            name: "send",
            input: z.object({ id: z.string(), text: z.string() }),
            output: z.unknown(),
        });
        const refetch = defineRpc({
            name: "refetch",
            input: z.object({ id: z.string() }),
            output: z.unknown(),
        });
        const permission = defineRpc({
            name: "permission",
            input: z.object({ id: z.string(), requestId: z.string() }),
            output: z.unknown(),
        });
        export default function contribute(server) {
            server.handle(send, async ({ id, text }, { paseo }) => {
                const result = await paseo.agents.ref(id).send(text);
                return { result: result === undefined ? "undefined" : typeof result };
            });
            server.handle(refetch, async ({ id }, { paseo }) => {
                const page = await paseo.agents.ref(id).timeline.refetch({
                    direction: "tail", limit: 1, wholeTurns: true
                });
                return {
                    agentId: page.agentId,
                    direction: page.direction,
                    count: page.entries.length,
                    types: page.entries.map(entry => entry.item.type),
                };
            });
            server.handle(permission, async ({ id, requestId }, { paseo }) => {
                const result = await paseo.agents.ref(id).respondToPermission({
                    requestId,
                    response: { behavior: "allow" },
                });
                return { result: result === undefined ? "undefined" : typeof result };
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent(&mut client, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    client
        .request(
            json!({"type":"plugin.directory.install.request","path":source.path()}),
            "plugin.directory.install.response",
        )
        .await;

    let sent = invoke(
        &mut client,
        "send",
        json!({"id":id,"text":"run a tool that needs permission"}),
    )
    .await;
    assert_eq!(sent, json!({"result":"undefined"}), "{sent}");
    let permission = permission_request(&mut client).await;
    assert_eq!(permission["agentId"], id);
    let request_id = permission["request"]["id"].as_str().unwrap().to_owned();

    let allowed = invoke(
        &mut client,
        "permission",
        json!({"id":id,"requestId":request_id}),
    )
    .await;
    assert_eq!(allowed, json!({"result":"undefined"}), "{allowed}");
    let resolved = client.event("agent_permission_resolved").await;
    assert_eq!(resolved["requestId"], request_id);
    assert_eq!(resolved["resolution"]["behavior"], "allow");

    let mut page = Value::Null;
    for _ in 0..100 {
        page = invoke(&mut client, "refetch", json!({"id":id})).await;
        if page["count"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(page["agentId"], id, "{page}");
    assert_eq!(page["direction"], "tail", "{page}");
    assert!(page["count"].as_u64().unwrap() > 0, "{page}");
    assert!(
        page["types"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kind| kind == "user_message"),
        "{page}"
    );
    daemon.shutdown().await.unwrap();
}
