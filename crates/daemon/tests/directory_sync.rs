#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

async fn create(client: &mut Client, dir: &tempfile::TempDir, background: bool) -> Value {
    let reply = client
        .request(
            json!({
                "type":"workspace.create.request", "background":background,
                "source":{"kind":"directory","path":dir.path()}
            }),
            "workspace.create.response",
        )
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    reply["workspace"].clone()
}

async fn archive(client: &mut Client, id: &Value) {
    let reply = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":id}),
            "archive_workspace_response",
        )
        .await;
    assert!(reply["archivedAt"].is_string(), "{reply}");
}

fn cursor(page: &Value) -> Value {
    json!({"generation":page["sync"]["generation"],"afterSeq":page["sync"]["headSeq"]})
}

async fn workspaces(client: &mut Client, sync: Value, background: bool, subscribe: bool) -> Value {
    let mut request = json!({
        "type":"fetch_workspaces_request", "sync":sync, "includeBackground":background,
        "page":{"limit":1}
    });
    if subscribe {
        request["subscribe"] = json!({});
    }
    let page = client.request(request, "fetch_workspaces_response").await;
    assert_eq!(
        page["pageInfo"],
        json!({"nextCursor":null,"prevCursor":null,"hasMore":false})
    );
    assert_eq!(page["emptyProjects"], json!([]));
    page
}

async fn projects(client: &mut Client, sync: Value) -> Value {
    client
        .request(
            json!({"type":"project.list.request","sync":sync}),
            "project.list.response",
        )
        .await
}

fn check_event(event: &Value, page: &Value, kind: &str) {
    assert_eq!(event["kind"], kind, "{event}");
    assert_eq!(event["generation"], page["sync"]["generation"]);
    assert!(event["seq"].as_u64().unwrap() > 0);
    assert_eq!(event["seq"], page["sync"]["headSeq"]);
}

fn check_snapshot(page: &Value, reason: &str) {
    assert_eq!(page["sync"]["mode"], "snapshot");
    assert_eq!(page["sync"]["reason"], reason);
    assert_eq!(page["sync"]["removals"], json!([]));
}

fn check_removal(page: &Value, id: &Value) {
    assert_eq!(page["sync"]["mode"], "changes");
    assert_eq!(
        page["sync"]["removals"],
        json!([{"id":id, "seq":page["sync"]["headSeq"]}])
    );
}

#[tokio::test]
async fn workspace_changes_match_creator_and_subscriber_versions_across_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, None).await;
    create(&mut writer, &other, false).await;
    writer.events.clear();
    let initial = workspaces(&mut reader, json!({}), false, true).await;
    check_snapshot(&initial, "no_cursor");
    uuid::Uuid::parse_str(initial["sync"]["generation"].as_str().unwrap()).unwrap();
    assert_eq!(initial["entries"][0]["syncSeq"], initial["sync"]["headSeq"]);

    let ws = create(&mut writer, &dir, false).await;
    let id = &ws["id"];
    let created = workspaces(&mut reader, cursor(&initial), false, false).await;
    assert_eq!(created["sync"]["mode"], "changes");
    assert_eq!(
        created["sync"]["headSeq"],
        initial["sync"]["headSeq"].as_u64().unwrap() + 1
    );
    assert_eq!(created["entries"].as_array().unwrap().len(), 1);
    assert_eq!(created["entries"][0]["id"], *id);
    assert_eq!(created["entries"][0]["syncSeq"], created["sync"]["headSeq"]);
    for client in [&mut writer, &mut reader] {
        let event = client.event("workspace_update").await;
        check_event(&event, &created, "upsert");
        assert_eq!(event["workspace"]["id"], *id);
    }

    let rename = writer
        .request(
            json!({"type":"workspace.title.set.request","workspaceId":id,"title":"Renamed"}),
            "workspace.title.set.response",
        )
        .await;
    assert_eq!(rename["accepted"], true);
    let event = reader.event("workspace_update").await;
    let renamed = workspaces(&mut writer, cursor(&created), false, false).await;
    check_event(&event, &renamed, "upsert");
    assert_eq!(renamed["entries"].as_array().unwrap().len(), 1);
    assert_eq!(renamed["entries"][0]["id"], *id);
    assert_eq!(renamed["entries"][0]["title"], "Renamed");
    assert_eq!(renamed["entries"][0]["syncSeq"], event["seq"]);

    let stale = workspaces(
        &mut writer,
        json!({"generation":"old","afterSeq":100}),
        false,
        false,
    )
    .await;
    check_snapshot(&stale, "generation_changed");
    assert_eq!(stale["entries"].as_array().unwrap().len(), 2);
    let resumed = workspaces(&mut writer, cursor(&renamed), false, true).await;
    assert_eq!(resumed["entries"], json!([]));
    assert_eq!(cursor(&resumed), cursor(&renamed));
    archive(&mut writer, id).await;
    let removed = workspaces(&mut reader, cursor(&renamed), false, false).await;
    check_removal(&removed, id);
    assert_eq!(removed["entries"], json!([]));
    for client in [&mut reader, &mut writer] {
        let archiving = client.event("workspace_update").await;
        assert!(archiving["workspace"]["archivingAt"].is_string());
        let event = client.event("workspace_update").await;
        check_event(&event, &removed, "remove");
        assert_eq!(event["id"], *id);
        assert_eq!(event["seq"], archiving["seq"].as_u64().unwrap() + 1);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_visibility_scopes_share_sequences_and_reject_filtered_sync() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, None).await;
    let error = reader
        .request(
            json!({
                "type":"fetch_workspaces_request", "sync":{}, "filter":{}, "subscribe":{}
            }),
            "rpc_error",
        )
        .await;
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(error["requestType"], "fetch_workspaces_request");
    let visible = create(&mut writer, &dir, false).await;
    let initial = workspaces(&mut reader, json!({}), false, false).await;
    let full = workspaces(&mut reader, cursor(&initial), true, true).await;
    check_snapshot(&full, "generation_changed");
    assert_eq!(
        full["sync"]["generation"],
        format!(
            "{}:background",
            initial["sync"]["generation"].as_str().unwrap()
        )
    );
    assert_eq!(full["entries"], initial["entries"]);
    let hidden = create(&mut writer, &other, true).await;
    let update = reader.event("workspace_update").await;
    let changed = workspaces(&mut reader, cursor(&full), true, false).await;
    check_event(&update, &changed, "upsert");
    assert_eq!(changed["entries"][0]["id"], hidden["id"]);
    let foreground = workspaces(&mut reader, cursor(&initial), false, false).await;
    assert_eq!(foreground["entries"], json!([]));
    assert_eq!(foreground["sync"]["removals"], json!([]));
    assert_eq!(foreground["sync"]["headSeq"], changed["sync"]["headSeq"]);
    let legacy = reader
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(legacy["entries"][0]["id"], visible["id"]);
    assert_eq!(legacy["pageInfo"]["totalCount"], 1);
    assert!(legacy.get("sync").is_none());
    assert!(legacy["entries"][0].get("syncSeq").is_none());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_changes_include_empty_projects_and_match_update_frames() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, None).await;
    create(&mut writer, &other, false).await;
    let initial = projects(&mut reader, json!({})).await;
    check_snapshot(&initial, "no_cursor");
    assert_eq!(initial["projects"][0]["syncSeq"], 1);
    reader
        .request(
            json!({"type":"session.events.set_subscription.request","events":["project.update"]}),
            "session.events.set_subscription.response",
        )
        .await;
    let ws = create(&mut writer, &dir, false).await;
    let id = &ws["projectId"];
    let added = projects(&mut writer, cursor(&initial)).await;
    let event = reader.event("project.update").await;
    check_event(&event, &added, "upsert");
    assert_eq!(added["sync"]["mode"], "changes");
    assert_eq!(added["projects"], json!([event["project"]]));
    assert_eq!(added["projects"][0]["syncSeq"], event["seq"]);
    archive(&mut writer, &ws["id"]).await;
    let empty = projects(&mut reader, json!({"generation":"old","afterSeq":0})).await;
    check_snapshot(&empty, "generation_changed");
    assert_eq!(empty["projects"].as_array().unwrap().len(), 2);
    assert_eq!(cursor(&empty), cursor(&added));
    let legacy = reader
        .request(
            json!({"type":"project.list.request"}),
            "project.list.response",
        )
        .await;
    assert!(legacy.get("sync").is_none());
    assert!(legacy["projects"][0].get("syncSeq").is_none());

    let renamed = writer
        .request(
            json!({"type":"project.rename.request","projectId":id,"customName":"Empty"}),
            "project.rename.response",
        )
        .await;
    assert_eq!(renamed["accepted"], true);
    let event = reader.event("project.update").await;
    let changed = projects(&mut reader, cursor(&empty)).await;
    check_event(&event, &changed, "upsert");
    assert_eq!(changed["projects"], json!([event["project"]]));
    assert_eq!(changed["projects"][0]["projectDisplayName"], "Empty");
    assert_eq!(changed["projects"][0]["syncSeq"], event["seq"]);
    assert_eq!(event["seq"], added["sync"]["headSeq"].as_u64().unwrap() + 1);
    let removed = writer
        .request(
            json!({"type":"project.remove.request","projectId":id}),
            "project.remove.response",
        )
        .await;
    assert_eq!(removed["accepted"], true);
    let event = reader.event("project.update").await;
    let page = projects(&mut writer, cursor(&changed)).await;
    check_event(&event, &page, "remove");
    check_removal(&page, id);
    assert_eq!(event["projectId"], *id);
    assert_eq!(page["projects"], json!([]));
    daemon.shutdown().await.unwrap();
}
