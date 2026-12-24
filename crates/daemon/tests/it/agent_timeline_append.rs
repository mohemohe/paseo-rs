//! Upstream v0.20.3 plugin-bound sockets and agent.timeline.append.
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use futures_util::{SinkExt, StreamExt};
use paseo_core::{
    database::open_paseo_database,
    timeline::{TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend},
};
use paseo_daemon::DaemonHandle;
use paseo_protocol::{AgentTimelineAppendItem, PluginId, PositiveU64};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};

const APPEND: &str = "agent.timeline.append.request";
const RESPONSE: &str = "agent.timeline.append.response";

async fn plugin(
    daemon: &DaemonHandle,
    name: &str,
    permissions: Option<Value>,
) -> Client<DuplexStream> {
    let socket = daemon
        .attach_plugin_socket(PluginId::new(name).unwrap())
        .await
        .unwrap();
    Client::hello(
        socket,
        format!("plugin:{name}"),
        permissions,
        Some(json!({"owned_subscriptions":true})),
    )
    .await
    .0
}

fn append(id: &str, data: Value) -> Value {
    serde_json::to_value(paseo_client::agent_timeline_append_request(
        "write",
        id,
        AgentTimelineAppendItem::Plugin {
            id: "status".into(),
            kind: "ci-check-2".into(),
            version: PositiveU64(1),
            data,
        },
    ))
    .unwrap()
}

async fn create(client: &mut Client, dir: &std::path::Path) -> Value {
    let created = client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"provider":"claude","cwd":dir,"model":"claude-sonnet-4-5"},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
            }),
            "agent.create.response",
        )
        .await;
    assert!(created["agent"]["id"].is_string(), "{created}");
    created["agent"].clone()
}

async fn history(client: &mut Client, id: &str) -> Value {
    let page = client
        .request(
            json!({"type":"fetch_agent_timeline_request","agentId":id,"limit":0}),
            "fetch_agent_timeline_response",
        )
        .await;
    assert!(page["error"].is_null(), "{page}");
    page
}

async fn next_plugin_item(client: &mut Client) -> Value {
    loop {
        let stream = client.event("agent_stream").await;
        if stream["event"]["item"]["type"] == "plugin" {
            return stream;
        }
    }
}

#[tokio::test]
async fn append_streams_persists_and_replaces_by_plugin_and_item_id() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude");
    std::fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let (mut reader, _) = Client::connect_with_capabilities(&daemon,None,Some(json!({
        "owned_subscriptions":true,"plugin_timeline_items":true,"timeline_rewind_operations":true
    }))).await;
    let agent = create(&mut reader, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    let subscription = reader
        .request(
            json!({
                "type":"agent.timeline.set_subscription.request","agentIds":[id]
            }),
            "agent.timeline.set_subscription.response",
        )
        .await;
    assert!(subscription["subscriptionId"].is_string());
    let mut writer = plugin(&daemon, "build", Some(json!(["workspace.write"]))).await;
    let mut request = append(id, json!({"state":"running"}));
    request["item"]["pluginId"] = json!("spoof");
    let first = writer.request(request, RESPONSE).await;
    assert!(
        first["seq"].is_u64() && first["epoch"].is_string(),
        "{first}"
    );
    let stream = next_plugin_item(&mut reader).await;
    assert_eq!(stream["subscriptionId"], subscription["subscriptionId"]);
    assert_eq!(stream["agentId"], id);
    assert_eq!(stream["seq"], first["seq"]);
    assert_eq!(stream["epoch"], first["epoch"]);
    let event = &stream["event"];
    assert_eq!(event["type"], "timeline");
    assert_eq!(event["provider"], "claude");
    assert_eq!(
        event["item"],
        json!({"type":"plugin","pluginId":"build","id":"status",
        "kind":"ci-check-2","version":1.0,"data":{"state":"running"}})
    );
    let page = history(&mut reader, id).await;
    assert_eq!(page["entries"][0]["item"], event["item"]);
    assert_eq!(page["entries"][0]["seqEnd"], first["seq"]);
    assert_eq!(page["epoch"], first["epoch"]);
    assert!(page["agent"]["updatedAt"].as_str().unwrap() > agent["updatedAt"].as_str().unwrap());

    let second = writer.request(append(id, json!(["done"])), RESPONSE).await;
    assert!(second["seq"].as_u64().unwrap() > first["seq"].as_u64().unwrap());
    assert_eq!(next_plugin_item(&mut reader).await["seq"], second["seq"]);
    let page = history(&mut reader, id).await;
    let rows = page["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seqStart"], first["seq"]);
    assert_eq!(rows[0]["seqEnd"], second["seq"]);
    assert_eq!(rows[0]["item"]["data"], json!(["done"]));

    let mut other = plugin(&daemon, "other", None).await;
    other.request(append(id, Value::Null), RESPONSE).await;
    assert_eq!(
        next_plugin_item(&mut reader).await["event"]["item"]["pluginId"],
        "other"
    );
    let page = history(&mut reader, id).await;
    assert_eq!(page["entries"].as_array().unwrap().len(), 2);
    let mut legacy = Client::connect(&daemon, None).await;
    assert_eq!(history(&mut legacy, id).await["entries"], json!([]));

    // Retire the old rows so the writer and the rewind-capable reader use different epochs.
    {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&db)
            .retire(
                &TimelineScope::root(id.to_owned()),
                first["seq"].as_i64().unwrap(),
                |_, _| vec![],
            )
            .unwrap();
    }
    let boundary = "é".repeat(32_767); // 65,534 UTF-8 bytes plus JSON quotes
    let third = writer.request(append(id, json!(boundary)), RESPONSE).await;
    assert_eq!(
        third["epoch"],
        format!("{}.r1", first["epoch"].as_str().unwrap())
    );
    let stream = next_plugin_item(&mut reader).await;
    assert_eq!(stream["epoch"], first["epoch"]);
    assert_eq!(stream["event"]["item"]["data"], boundary);

    // Fail the SQLite commit on this disposable daemon. The caller must not get
    // a successful acknowledgement for an item missing from history.
    {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        db.write(|connection| {
            connection.execute_batch(
                "CREATE TRIGGER refuse_append BEFORE INSERT ON timeline_rows
                 BEGIN SELECT RAISE(ABORT, 'test append failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    }
    let mut failed = append(id, Value::Null);
    failed["item"]["id"] = json!("fail");
    let error = writer.request(failed, "rpc_error").await;
    assert_eq!(error["code"], "handler_error");
    assert_eq!(
        error["error"],
        "Request failed: Failed to persist plugin timeline item"
    );
    assert_eq!(
        history(&mut reader, id).await["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_handler_appends_under_the_installed_plugin_identity() {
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
        r#"{"id":"build","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        source.path().join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const report = defineRpc({
            name: "report", input: z.string(),
            output: z.object({ seq: z.number(), epoch: z.string() })
        });
        export default function contribute(server) {
            server.handle(report, async (id, { paseo }) => {
                const agent = paseo.agents.ref(id);
                return await agent.timeline.append({
                    type: "plugin", id: "result", kind: "check", version: 1,
                    pluginId: "spoof", data: { success: true }
                }).catch(error => {
                    if (!(error instanceof Error)) throw new Error("Expected an Error");
                    throw new Error("append failed: " + error.message);
                });
            });
            return () => {};
        }"#,
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_capabilities(
        &daemon,
        None,
        Some(json!({"owned_subscriptions":true,"plugin_timeline_items":true})),
    )
    .await;
    let agent = create(&mut client, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    client
        .request(
            json!({"type":"plugin.directory.install.request","path":source.path()}),
            "plugin.directory.install.response",
        )
        .await;
    let report = |id: &str| {
        json!({
            "type":"plugin.rpc.invoke.request","pluginId":"build","method":"report","input":id
        })
    };
    let error = client.request(report("missing"), "rpc_error").await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("append failed: Request failed: Unknown agent 'missing'"),
        "{error}"
    );
    let reply = client
        .request(report(id), "plugin.rpc.invoke.response")
        .await;
    let page = history(&mut client, id).await;
    let row = &page["entries"][0];
    assert_eq!(row["item"]["pluginId"], "build");
    assert_eq!(row["item"]["data"], json!({"success": true}));
    assert_eq!(reply["output"]["seq"], row["seqEnd"]);
    assert_eq!(reply["output"]["epoch"], page["epoch"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_untrusted_sessions_invalid_items_and_unavailable_agents() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut normal = Client::connect(&daemon, None).await;
    let request = append("missing", Value::Null);
    let error = normal.request(request.clone(), "rpc_error").await;
    assert_eq!(error["code"], "handler_error");
    assert_eq!(
        error["error"],
        "Request failed: Only plugin sessions can append plugin timeline items"
    );
    let mut denied = plugin(
        &daemon,
        "build",
        Some(json!(["workspace.read", "hub.execute"])),
    )
    .await;
    let error = denied.request(request.clone(), "rpc_error").await;
    assert_eq!(error["code"], "access_denied");
    let mut writer = plugin(&daemon, "build", None).await;
    for (key, value, reason) in [
        ("kind", json!("Bad_kind"), "kind"),
        ("kind", json!("1bad"), "kind"),
        ("kind", json!("a_b"), "kind"),
        ("version", json!(0), "positive"),
        ("version", json!(-1), "positive"),
        ("version", json!(1.25), "positive"),
        ("type", json!("notification"), "plugin"),
        ("data", json!(format!("{}a", "é".repeat(32_767))), "65536"),
        ("data", Value::Null, "Unknown agent"),
    ] {
        let mut invalid = request.clone();
        invalid["item"][key] = value;
        let error = writer.request(invalid, "rpc_error").await;
        assert_eq!(error["code"], "handler_error", "{error}");
        assert_eq!(error["requestType"], APPEND);
        let message = error["error"].as_str().unwrap();
        assert!(
            message.starts_with("Request failed: ") && message.contains(reason),
            "{message}"
        );
    }
    daemon.shutdown().await.unwrap();
}

async fn expect_invalid_hello<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    id: &str,
) {
    socket
        .send(Message::text(
            json!({"type":"hello","clientId":id,"clientType":"cli",
        "protocolVersion":1})
            .to_string(),
        ))
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Close(Some(close)) = frame else {
        panic!("unexpected hello reply: {frame:?}")
    };
    assert_eq!(u16::from(close.code), 4002);
    assert_eq!(close.reason.as_str(), "Invalid plugin clientId");
}

#[tokio::test]
async fn reserved_hello_requires_the_matching_bound_socket() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let (external, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    expect_invalid_hello(external, " plugin:build ").await;
    for id in ["plugin:other", "ordinary"] {
        let socket = daemon
            .attach_plugin_socket(PluginId::new("build").unwrap())
            .await
            .unwrap();
        expect_invalid_hello(socket, id).await;
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn password_exemption_requires_a_bound_plugin_socket() {
    use super::transport::{client_request, connect_with_hello, receive_close};

    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required fake Claude");
    let password = "test-password";
    let hash = paseo_core::auth::bcrypt_hash(password, 4).unwrap();
    std::fs::write(
        home.path().join("config.json"),
        json!({
            "daemon":{"auth":{"password":hash}},
            "agents":{"providers":{"claude":{"command":[fake]}}}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let addr = daemon.local_addr();
    let mut missing = connect_with_hello(addr).await;
    assert_eq!(
        receive_close(&mut missing).await,
        (4401, "Password required".into())
    );

    let authenticated = || {
        client_request(addr, "/ws", &[]).with_header("Authorization", format!("Bearer {password}"))
    };
    let (external, _) = connect_async(authenticated()).await.unwrap();
    expect_invalid_hello(external, "plugin:build").await;
    let (socket, _) = connect_async(authenticated()).await.unwrap();
    let (mut owner, _) = Client::hello(socket, "owner".into(), None, None).await;
    let agent = create(&mut owner, dir.path()).await;
    let id = agent["id"].as_str().unwrap();
    let mut writer = plugin(&daemon, "build", Some(json!(["workspace.write"]))).await;
    let result = writer
        .request(append(id, json!({"state":"running"})), RESPONSE)
        .await;
    assert!(result["seq"].is_u64(), "{result}");
    daemon.shutdown().await.unwrap();
}
