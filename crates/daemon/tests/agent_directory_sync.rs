#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use paseo_core::registry::{RegistryPaths, WorkspaceRegistry};
use serde_json::{Value, json};
use tempfile::TempDir;
use workspace_rpc::{Client, start};

fn configured_home() -> Option<TempDir> {
    let home = tempfile::tempdir().unwrap();
    let command = fake_claude::find()
        .inspect_err(|error| eprintln!("skipping agent_directory_sync: {error}"))
        .ok()?;
    std::fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[command]}}}}).to_string(),
    )
    .unwrap();
    Some(home)
}

async fn create(client: &mut Client, dir: &TempDir, title: &str) -> Value {
    let reply = client
        .request(
            json!({"type":"agent.create.request",
                "config":{"provider":"claude","cwd":dir.path(),"title":title},
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream"}}),
            "agent.create.response",
        )
        .await;
    assert!(reply["agent"]["id"].is_string(), "{reply}");
    reply["agent"].clone()
}

async fn archive(client: &mut Client, id: &Value) {
    let reply = client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    assert!(reply["archivedAt"].is_string(), "{reply}");
}

fn cursor(page: &Value) -> Value {
    json!({"generation":page["sync"]["generation"],"afterSeq":page["sync"]["headSeq"]})
}

async fn sync(client: &mut Client, cursor: Value) -> Value {
    let page = client
        .request(
            json!({"type":"fetch_agents_request","scope":"active","sync":cursor,"page":{"limit":1}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(
        page["pageInfo"],
        json!({"nextCursor":null,"prevCursor":null,"hasMore":false})
    );
    page
}

fn check_removal(page: &Value, id: &Value) {
    assert_eq!(page["sync"]["mode"], "changes");
    assert_eq!(page["entries"], json!([]));
    assert_eq!(
        page["sync"]["removals"],
        json!([{"id":id,"seq":page["sync"]["headSeq"]}])
    );
}

#[tokio::test]
async fn sync_without_subscribers_tracks_mutations_and_resets_invalid_cursors() {
    let Some(home) = configured_home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let error = client
        .request(
            json!({"type":"fetch_agents_request","scope":"active","sync":{},"filter":{},"subscribe":{}}),
            "rpc_error",
        )
        .await;
    assert_eq!(error["code"], "invalid_request");
    let first = create(&mut client, &dir, "First").await;
    // A completed turn provides the persistence handle needed by refresh.
    client
        .request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[first["id"]]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    client
        .request(
            json!({"type":"send_agent_message_request","agentId":first["id"],"text":"hello"}),
            "send_agent_message_response",
        )
        .await;
    while client.event("agent_stream").await["event"]["type"] != "turn_completed" {}
    let initial = sync(&mut client, json!({})).await;
    assert_eq!(initial["sync"]["mode"], "snapshot");
    assert_eq!(initial["sync"]["reason"], "no_cursor");
    assert_eq!(initial["entries"][0]["agent"]["id"], first["id"]);
    assert_eq!(initial["entries"][0]["syncSeq"], initial["sync"]["headSeq"]);

    let second = create(&mut client, &dir, "Second").await;
    let added = sync(&mut client, cursor(&initial)).await;
    assert_eq!(added["sync"]["mode"], "changes");
    assert_eq!(added["entries"].as_array().unwrap().len(), 1);
    assert_eq!(added["entries"][0]["agent"]["id"], second["id"]);
    assert_eq!(added["entries"][0]["syncSeq"], added["sync"]["headSeq"]);
    let mut future = cursor(&added);
    future["afterSeq"] = json!(added["sync"]["headSeq"].as_u64().unwrap() + 10);
    for (request, reason) in [
        (
            json!({"generation":"stale","afterSeq":0}),
            "generation_changed",
        ),
        (future, "cursor_expired"),
    ] {
        let reset = sync(&mut client, request).await;
        assert_eq!(reset["sync"]["mode"], "snapshot");
        assert_eq!(reset["sync"]["reason"], reason);
        assert_eq!(reset["entries"].as_array().unwrap().len(), 2);
        assert_eq!(cursor(&reset), cursor(&added));
    }

    archive(&mut client, &first["id"]).await;
    let archived = sync(&mut client, cursor(&added)).await;
    check_removal(&archived, &first["id"]);
    let reply = client
        .request(
            json!({"type":"refresh_agent_request","agentId":first["id"]}),
            "status",
        )
        .await;
    assert_eq!(reply["status"], "agent_refreshed");
    let restored = sync(&mut client, cursor(&archived)).await;
    assert_eq!(restored["entries"][0]["agent"]["id"], first["id"]);
    assert_eq!(restored["sync"]["removals"], json!([]));
    client
        .request(
            json!({"type":"delete_agent_request","agentId":second["id"]}),
            "agent_deleted",
        )
        .await;
    let deleted = sync(&mut client, cursor(&restored)).await;
    check_removal(&deleted, &second["id"]);

    // Neither endpoint snapshot contains this agent. Only publication-time
    // sequencing can preserve its tombstone without any directory subscriber.
    let transient = create(&mut client, &dir, "Transient").await;
    archive(&mut client, &transient["id"]).await;
    let delta = sync(&mut client, cursor(&deleted)).await;
    check_removal(&delta, &transient["id"]);
    assert!(
        delta["sync"]["headSeq"].as_u64().unwrap()
            >= deleted["sync"]["headSeq"].as_u64().unwrap() + 2
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn sync_frames_match_deltas_and_legacy_frames_stay_unversioned() {
    let Some(home) = configured_home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, None).await;
    let mut legacy = Client::connect(&daemon, None).await;
    let agent = create(&mut writer, &dir, "Observed").await;
    let id = &agent["id"];
    let initial = sync(&mut writer, json!({})).await;
    let full = reader
        .request(
            json!({"type":"fetch_agents_request","scope":"active","sync":cursor(&initial),
                "includeBackground":true,"subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(full["sync"]["reason"], "generation_changed");
    assert_eq!(
        full["sync"]["generation"],
        format!(
            "{}:background-workspaces",
            initial["sync"]["generation"].as_str().unwrap()
        )
    );
    legacy
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let reply = writer
        .request(
            json!({"type":"agent.metadata.update.request","agentId":id,"patch":{"foo":42}}),
            "agent.metadata.update.response",
        )
        .await;
    assert_eq!(reply["accepted"], true);
    let changed = sync(&mut writer, cursor(&initial)).await;
    assert_eq!(changed["sync"]["mode"], "changes");
    assert_eq!(changed["entries"][0]["agent"]["metadata"]["foo"], 42);
    let event = reader.event("agent_update").await;
    assert_eq!(event["subscriptionId"], full["subscriptionId"]);
    assert_eq!(event["kind"], "upsert");
    assert_eq!(event["generation"], full["sync"]["generation"]);
    assert_eq!(event["seq"], changed["entries"][0]["syncSeq"]);
    let plain = legacy.event("agent_update").await;
    assert_eq!(plain["agent"]["id"], *id);
    assert!(plain.get("generation").is_none());
    assert!(plain.get("seq").is_none());

    let mut resumed = Client::connect(&daemon, None).await;
    let empty = resumed
        .request(
            json!({"type":"fetch_agents_request","scope":"active","sync":cursor(&changed),
                "subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["sync"]["mode"], "changes");
    archive(&mut writer, id).await;
    let removed = sync(&mut writer, cursor(&changed)).await;
    check_removal(&removed, id);
    let event = reader.event("agent_update").await;
    assert_eq!(event["kind"], "remove");
    assert_eq!(event["agentId"], *id);
    assert_eq!(event["generation"], full["sync"]["generation"]);
    assert_eq!(event["seq"], removed["sync"]["headSeq"]);
    let removal = resumed.event("agent_update").await;
    assert_eq!(removal["kind"], "remove");
    assert_eq!(removal["seq"], event["seq"]);
    assert_eq!(removal["generation"], empty["sync"]["generation"]);
    daemon.shutdown().await.unwrap();
}

async fn history(client: &mut Client, mut request: Value) -> Value {
    request["type"] = json!("fetch_agent_history_request");
    client
        .request(request, "fetch_agent_history_response")
        .await
}

#[tokio::test]
async fn history_search_pagination_and_archive_filters() {
    let Some(home) = configured_home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let alpha = create(&mut client, &dir, "Orchard Alpha").await;
    let beta = create(&mut client, &dir, "Orchard Beta").await;
    let outside = create(&mut client, &other, "Separate").await;
    archive(&mut client, &alpha["id"]).await;
    archive(&mut client, &outside["id"]).await;

    let mut request = json!({"search":"  orchrd  ","page":{"limit":1},
        "sort":[{"key":"title","direction":"asc"}]});
    let first = history(&mut client, request.clone()).await;
    assert_eq!(first["pageInfo"]["totalCount"], 2, "{first}");
    assert_eq!(first["entries"].as_array().unwrap().len(), 1);
    assert_eq!(first["entries"][0]["agent"]["id"], alpha["id"]);
    assert_eq!(first["pageInfo"]["hasMore"], true);
    request["page"]["cursor"] = first["pageInfo"]["nextCursor"].clone();
    let second = history(&mut client, request).await;
    assert_eq!(second["entries"][0]["agent"]["id"], beta["id"]);
    assert_eq!(second["pageInfo"]["totalCount"], 2);
    assert_eq!(second["pageInfo"]["hasMore"], false);
    let active = history(&mut client, json!({"filter":{"includeArchived":false}})).await;
    assert_eq!(active["pageInfo"]["totalCount"], 1);
    assert_eq!(active["entries"][0]["agent"]["id"], beta["id"]);
    let archived = history(&mut client, json!({
        "filter":{"workspaceId":alpha["workspaceId"],"archivedOnly":true,"excludeSubagents":true},
        "sort":[{"key":"archived_at","direction":"desc"}]
    })).await;
    assert_eq!(archived["pageInfo"]["totalCount"], 1);
    assert_eq!(archived["entries"][0]["agent"]["id"], alpha["id"]);
    let bad = client
        .request(
            json!({"type":"fetch_agent_history_request",
        "page":{"limit":1,"cursor":"invalid"}}),
            "rpc_error",
        )
        .await;
    assert_eq!(bad["code"], "fetch_agent_history_failed");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn history_keeps_persisted_agents_after_workspace_removal() {
    let Some(home) = configured_home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let agent = create(&mut client, &dir, "Lost placement").await;
    archive(&mut client, &agent["id"]).await;
    daemon.shutdown().await.unwrap();

    let registry = WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file);
    assert!(
        registry
            .remove(agent["workspaceId"].as_str().unwrap())
            .unwrap()
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let page = history(&mut client, json!({})).await;
    assert_eq!(page["pageInfo"]["totalCount"], 1);
    assert_eq!(page["entries"][0]["agent"]["id"], agent["id"]);
    assert_eq!(
        page["entries"][0]["project"]["checkout"]["cwd"],
        agent["cwd"]
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_undo_republishes_restored_agent_to_sync_subscribers() {
    let Some(home) = configured_home() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, None).await;
    let agent = create(&mut writer, &dir, "Undo").await;
    let workspace = &agent["workspaceId"];
    let archived = writer
        .request(
            json!({"type":"archive_workspace_request","workspaceId":workspace}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let initial = reader
        .request(
            json!({"type":"fetch_agents_request","scope":"active","sync":{},"subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(initial["entries"], json!([]));
    let undo = writer
        .request(
            json!({"type":"workspace.archive.undo.request","workspaceId":workspace}),
            "workspace.archive.undo.response",
        )
        .await;
    assert_eq!(undo["accepted"], true, "{undo}");
    let delta = sync(&mut writer, cursor(&initial)).await;
    assert_eq!(delta["sync"]["mode"], "changes");
    assert_eq!(delta["entries"][0]["agent"]["id"], agent["id"], "{delta}");
    let event = reader.event("agent_update").await;
    assert_eq!(event["kind"], "upsert");
    assert_eq!(event["agent"]["id"], agent["id"]);
    assert_eq!(event["generation"], initial["sync"]["generation"]);
    assert!(event["seq"].is_number());
    assert_eq!(event["seq"], delta["entries"][0]["syncSeq"]);
    daemon.shutdown().await.unwrap();
}
