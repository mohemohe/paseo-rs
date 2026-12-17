//! Plugin server handlers using the daemon-backed Paseo agent APIs.
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use paseo_core::{
    agent_storage::{AgentStorage, StoredAgentRecord},
    database::open_paseo_database,
    timeline::{
        TIMELINE_SCHEMA, TimelineEntry, TimelineScope, TimelineSeed, create_sqlite_timeline_backend,
    },
};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::sleep;

const PLUGIN_SOURCE: &str = r#"import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const send = defineRpc({
    name: "send",
    input: z.object({ id: z.string(), text: z.string(), messageId: z.string().optional() }),
    output: z.unknown(),
});
const refetch = defineRpc({
    name: "refetch",
    input: z.object({
        id: z.string(),
        limit: z.number().optional(),
        timeout: z.number().optional(),
    }),
    output: z.unknown(),
});
const permission = defineRpc({
    name: "permission",
    input: z.object({ id: z.string(), requestId: z.string() }),
    output: z.unknown(),
});
export default function contribute(server) {
    server.handle(send, async ({ id, text, messageId }, { paseo }) => {
        const options = messageId === undefined ? undefined : { messageId };
        const result = await paseo.agents.ref(id).send(text, options);
        return { result: result === undefined ? "undefined" : typeof result };
    });
    server.handle(refetch, async ({ id, limit, timeout }, { paseo }) => {
        const options = {
            direction: "tail",
            limit: limit === undefined ? 1 : limit,
            wholeTurns: limit === undefined,
        };
        if (timeout !== undefined) options.timeout = timeout;
        return paseo.agents.ref(id).timeline.refetch(options).then(page => ({
            agentId: page.agentId,
            direction: page.direction,
            count: page.entries.length,
            types: page.entries.map(entry => entry.item.type),
            entries: page.entries.map(entry => ({
                type: entry.item.type,
                text: entry.item.text === undefined ? null : entry.item.text,
                messageId: entry.item.messageId === undefined ? null : entry.item.messageId,
                collapsed: entry.collapsed,
            })),
        }), error => ({
            error: error instanceof Error ? error.message : String(error),
            fallback: true,
        }));
    });
    server.handle(permission, async ({ id, requestId }, { paseo }) => {
        return paseo.agents.ref(id).respondToPermission({
            requestId,
            response: { behavior: "allow" },
        }).then(result => ({
            result: result === undefined ? "undefined" : typeof result,
        }), error => ({
            error: error instanceof Error ? error.message : String(error),
        }));
    });
    return () => {};
}"#;

fn write_plugin(home: &Path, source: &Path) {
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        home.join("config.json"),
        json!({
            "version":1, "pluginsEnabled":true,
            "agents":{"providers":{"claude":{"command":[fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"paseo-api","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(source.join("index.server.ts"), PLUGIN_SOURCE).unwrap();
}

async fn install_plugin(client: &mut Client, source: &Path) {
    client
        .request(
            json!({"type":"plugin.directory.install.request","path":source}),
            "plugin.directory.install.response",
        )
        .await;
}

async fn create_agent_with_script(client: &mut Client, dir: &Path, script: &str) -> Value {
    let created = client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":dir,"model":"claude-sonnet-4-5"},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"].clone()
}

async fn create_agent(client: &mut Client, dir: &Path) -> Value {
    create_agent_with_script(client, dir, "permission-allow").await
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
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent(&mut client, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let sent_text = "run a tool that needs permission";
    let sent = invoke(&mut client, "send", json!({"id":id,"text":sent_text})).await;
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
    let entries = page["entries"].as_array().unwrap();
    let user_texts: Vec<&str> = entries
        .iter()
        .filter(|entry| entry["type"] == "user_message")
        .filter_map(|entry| entry["text"].as_str())
        .collect();
    assert_eq!(user_texts, vec![sent_text], "{page}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refetch_timeout_rejects_with_upstream_error_and_handler_continues() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent_with_script(&mut client, dir.path(), "stream").await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let timed_out = invoke(
        &mut client,
        "refetch",
        json!({"id":id,"limit":1,"timeout":0.000001}),
    )
    .await;
    assert_eq!(
        timed_out["error"], "No response to fetch_agent_timeline_request after 0.000001ms",
        "{timed_out}"
    );
    assert_eq!(timed_out["fallback"], true, "{timed_out}");

    let page = invoke(&mut client, "refetch", json!({"id":id,"limit":1})).await;
    assert_eq!(page["agentId"], id, "{page}");
    daemon.shutdown().await.unwrap();
}

fn seed_reasoning_history(home: &Path) {
    AgentStorage::new(home.join("agents"))
        .upsert(StoredAgentRecord::minimal(
            "reasoning-agent",
            "claude",
            "/repo",
            "2026-01-01T00:00:00.000Z",
        ))
        .unwrap();
    let database = open_paseo_database(home, &[TIMELINE_SCHEMA]).unwrap();
    create_sqlite_timeline_backend(&database)
        .create(
            &TimelineScope::root("reasoning-agent"),
            &TimelineSeed {
                entries: vec![
                    TimelineEntry::new(json!({"type":"user_message","text":"think"})),
                    TimelineEntry::new(json!({"type":"reasoning","text":"first "})),
                    TimelineEntry::new(json!({"type":"reasoning","text":"second"})),
                ],
                epoch: Some("epoch".into()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refetch_keeps_reasoning_merge_for_plugin_sessions() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    seed_reasoning_history(home.path());
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let page = invoke(
        &mut client,
        "refetch",
        json!({"id":"reasoning-agent","limit":10}),
    )
    .await;
    let entries = page["entries"].as_array().unwrap();
    let reasoning = entries
        .iter()
        .find(|entry| entry["type"] == "reasoning")
        .unwrap_or_else(|| panic!("missing reasoning entry: {page}"));
    assert_eq!(reasoning["text"], "first second", "{page}");
    assert!(
        reasoning["collapsed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kind| kind == "reasoning_merge"),
        "{page}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_treats_empty_message_id_as_a_fresh_message() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let agent = create_agent_with_script(&mut client, dir.path(), "stream").await;
    let id = agent["id"].as_str().unwrap();
    install_plugin(&mut client, source.path()).await;

    let first = invoke(
        &mut client,
        "send",
        json!({"id":id,"text":"first payload","messageId":""}),
    )
    .await;
    assert_eq!(first, json!({"result":"undefined"}), "{first}");
    for _ in 0..200 {
        let page = invoke(&mut client, "refetch", json!({"id":id,"limit":20})).await;
        if page["types"]
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind == "assistant_message"))
        {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }

    let second = invoke(
        &mut client,
        "send",
        json!({"id":id,"text":"second payload","messageId":""}),
    )
    .await;
    assert_eq!(second, json!({"result":"undefined"}), "{second}");

    let mut page = Value::Null;
    for _ in 0..200 {
        page = invoke(&mut client, "refetch", json!({"id":id,"limit":20})).await;
        let texts: Vec<&str> = page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["type"] == "user_message")
            .filter_map(|entry| entry["text"].as_str())
            .collect();
        if texts.contains(&"first payload") && texts.contains(&"second payload") {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let users: Vec<&Value> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["type"] == "user_message")
        .collect();
    let texts: Vec<&str> = users
        .iter()
        .filter_map(|entry| entry["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"first payload") && texts.contains(&"second payload"),
        "{page}"
    );
    let ids: Vec<&str> = users
        .iter()
        .filter_map(|entry| entry["messageId"].as_str())
        .collect();
    assert_eq!(ids.len(), 2, "{page}");
    assert!(ids.iter().all(|id| !id.is_empty()), "{page}");
    assert_ne!(ids[0], ids[1], "{page}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respond_to_permission_rejects_an_unknown_agent() {
    let home = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    write_plugin(home.path(), source.path());
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install_plugin(&mut client, source.path()).await;

    let reply = invoke(
        &mut client,
        "permission",
        json!({"id":"missing","requestId":"req-missing"}),
    )
    .await;
    assert_eq!(reply, json!({"error":"Unknown agent 'missing'"}), "{reply}");
    daemon.shutdown().await.unwrap();
}
