#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;
use serde_json::{Value, json};
use workspace_rpc::{Client, start};

const LIST: &str = "workspace.label.list.response";
const UPDATE: &str = "workspace.label.update.response";
const DELETE: &str = "workspace.label.delete.response";
const INSPECT: &str = "workspace.label.delete.inspect.response";

async fn check_workspaces(reader: &mut Client, sub: &Value, ids: &[Value], labels: Value) {
    let mut pending = ids.to_vec();
    for _ in ids {
        let event = reader.event("workspace_update").await;
        assert_eq!(event["kind"], "upsert");
        assert_eq!(event["subscriptionId"], *sub);
        let workspace = &event["workspace"];
        let id = &workspace["id"];
        let index = pending
            .iter()
            .position(|expected| expected == id)
            .expect("one update per workspace");
        pending.remove(index);
        assert_eq!(workspace["labels"], labels);
        let fetched = reader
            .request(
                json!({"type":"fetch_workspace_request","workspaceId":id}),
                "fetch_workspace_response",
            )
            .await;
        assert_eq!(fetched["workspace"]["labels"], labels);
    }
}

#[tokio::test]
async fn rename_inspect_and_delete_update_both_assignments_and_the_journal() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let mut ids = vec![];
    for dir in &dirs {
        let created = writer.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()}}), "workspace.create.response").await;
        let id = &created["workspace"]["id"];
        writer
            .request(
                json!({"type":"workspace.label.assignment.set.request","workspaceId":id,
            "label":{"name":"Before","color":"red"},"assigned":true}),
                "workspace.label.assignment.set.response",
            )
            .await;
        ids.push(id.clone());
    }
    assert_ne!(ids[0], ids[1]);
    let sub = reader
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let catalog = reader
        .request(
            json!({"type":"workspace.label.list.request","subscribe":{}}),
            LIST,
        )
        .await;
    let label_sub = &catalog["subscriptionId"];
    let rename = json!({"type":"workspace.label.update.request","name":"Before","newName":"After","color":"teal"});
    let delete = json!({"type":"workspace.label.delete.request","name":"After"});
    let inspect = json!({"type":"workspace.label.delete.inspect.request","name":"After"});
    for request in [rename.clone(), delete.clone()] {
        assert_eq!(
            reader.request(request, "rpc_error").await["code"],
            "access_denied"
        );
    }
    let renamed = writer.request(rename, UPDATE).await;
    assert_eq!(renamed["affectedWorkspaceCount"], 2);
    assert_eq!(renamed["label"], json!({"name":"After","color":"teal"}));
    let event = reader.event("workspace.label.update").await;
    assert_eq!(event["kind"], "upsert");
    assert_eq!(event["label"], renamed["label"]);
    assert_eq!(event["previousName"], "Before");
    assert_eq!(event["subscriptionId"], *label_sub);
    check_workspaces(&mut reader, &sub["subscriptionId"], &ids, json!(["After"])).await;
    assert_eq!(
        reader.request(inspect.clone(), INSPECT).await["affectedWorkspaceCount"],
        2
    );
    assert_eq!(
        reader
            .request(json!({"type":"workspace.label.list.request"}), LIST)
            .await["labels"],
        json!([renamed["label"]])
    );
    assert_eq!(
        writer.request(delete.clone(), DELETE).await["affectedWorkspaceCount"],
        2
    );
    let removed = reader.event("workspace.label.update").await;
    assert_eq!(removed["kind"], "remove");
    assert_eq!(removed["subscriptionId"], *label_sub);
    assert_eq!(removed["name"], "After");
    check_workspaces(&mut reader, &sub["subscriptionId"], &ids, Value::Null).await;
    let changes = reader.request(json!({"type":"workspace.label.list.request","sync":{"generation":event["generation"],"afterSeq":event["seq"]}}),LIST).await;
    assert_eq!(
        changes["sync"]["removals"],
        json!([{"name":"After","seq":removed["seq"]}])
    );
    assert_eq!(
        reader
            .request(json!({"type":"workspace.label.list.request"}), LIST)
            .await["labels"],
        json!([])
    );
    assert_eq!(
        reader.request(inspect, INSPECT).await["affectedWorkspaceCount"],
        0
    );
    assert_eq!(
        writer.request(delete, DELETE).await["affectedWorkspaceCount"],
        0
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn label_edit_errors_are_correlated_and_leave_the_catalog_unchanged() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()}}),"workspace.create.response").await;
    for name in ["One", "Two"] {
        client.request(json!({"type":"workspace.label.assignment.set.request","workspaceId":created["workspace"]["id"],
            "label":{"name":name,"color":"red"},"assigned":true}),"workspace.label.assignment.set.response").await;
    }
    let list = json!({"type":"workspace.label.list.request"});
    let before = client.request(list.clone(), LIST).await;
    for (name, code) in [("One", "label_name_taken"), ("Missing", "label_not_found")] {
        let error = client
            .request(
                json!({"type":"workspace.label.update.request","name":name,"newName":"two"}),
                "rpc_error",
            )
            .await;
        assert_eq!(error["requestType"], "workspace.label.update.request");
        assert_eq!(error["code"], code);
        assert!(error["error"].is_string());
    }
    let after = client.request(list, LIST).await;
    assert_eq!(before["labels"], after["labels"]);
    assert_eq!(before["sync"], after["sync"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn catch_up_removes_cached_labels_recolored_before_delete_or_rename() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client.request(
        json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()}}),
        "workspace.create.response",
    ).await;
    for name in ["Deleted", "Old"] {
        client.request(
            json!({"type":"workspace.label.assignment.set.request","workspaceId":created["workspace"]["id"],
                "label":{"name":name,"color":"red"},"assigned":true}),
            "workspace.label.assignment.set.response",
        ).await;
    }
    let snapshot = client
        .request(json!({"type":"workspace.label.list.request"}), LIST)
        .await;
    assert_eq!(snapshot["labels"].as_array().unwrap().len(), 2);
    let cursor = &snapshot["sync"];
    let seq = cursor["headSeq"].as_u64().unwrap();
    for name in ["Deleted", "Old"] {
        client
            .request(
                json!({"type":"workspace.label.update.request","name":name,"color":"blue"}),
                UPDATE,
            )
            .await;
    }
    client
        .request(
            json!({"type":"workspace.label.delete.request","name":"Deleted"}),
            DELETE,
        )
        .await;
    client
        .request(
            json!({"type":"workspace.label.update.request","name":"Old","newName":"New"}),
            UPDATE,
        )
        .await;
    let changes = client.request(
        json!({"type":"workspace.label.list.request","sync":{"generation":cursor["generation"],"afterSeq":seq}}),
        LIST,
    ).await;
    assert_eq!(changes["labels"], json!([{"name":"New","color":"blue"}]));
    assert_eq!(changes["sync"]["headSeq"], seq + 4);
    assert_eq!(
        changes["sync"]["removals"],
        json!([{"name":"Deleted","seq":seq+3},{"name":"Old","seq":seq+4}])
    );
    daemon.shutdown().await.unwrap();
}
