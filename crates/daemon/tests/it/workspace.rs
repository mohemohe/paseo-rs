use std::fs;
use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    SessionOutboundMessage, WSOutboundMessage, WorkspaceCreateResponsePayload, WorkspaceUpdateKind,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);
const NEGATIVE_TIMEOUT: Duration = Duration::from_millis(300);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("daemon should start")
}

async fn connect_with_hello(handle: &DaemonHandle) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed");
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "workspace-test",
            "clientType": "cli",
            "protocolVersion": 1,
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            let features = payload.features.expect("server_info features");
            assert_eq!(features.get("workspaceRequestReceipts"), Some(&json!(true)));
            for key in [
                "creationLifecycle",
                "entityMetadata",
                "directorySync",
                "agentHistorySearch",
                "archivedAgentsFilter",
            ] {
                assert_eq!(features.get(key), Some(&json!(true)), "{key}");
            }
            assert!(!features.contains_key("agentRequestReceipts"));
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }
    client
}

async fn send_json(client: &mut ClientWebSocket, value: Value) {
    bounded(client.send(Message::text(value.to_string())))
        .await
        .expect("client write should succeed");
}

async fn receive_outbound(client: &mut ClientWebSocket) -> WSOutboundMessage {
    let message = bounded(client.next())
        .await
        .expect("websocket closed before a message arrived")
        .expect("websocket read should succeed");
    match message {
        Message::Text(text) => {
            decode_ws_outbound_lenient(&text).expect("server sent a decodable outbound message")
        }
        other => panic!("expected a text message, received {other:?}"),
    }
}

fn decode_ws_outbound_lenient(text: &str) -> Option<WSOutboundMessage> {
    paseo_protocol::decode_ws_outbound(text).ok()
}

fn create_workspace_message(request_id: &str, path: &str) -> Value {
    json!({
        "type": "session",
        "message": {
            "type": "workspace.create.request",
            "requestId": request_id,
            "source": { "kind": "directory", "path": path },
        },
    })
}

fn fetch_workspaces_message(request_id: &str, subscribe: bool) -> Value {
    let mut message = json!({
        "type": "fetch_workspaces_request",
        "requestId": request_id,
    });
    if subscribe {
        message
            .as_object_mut()
            .expect("object")
            .insert("subscribe".to_owned(), json!({}));
    }
    json!({
        "type": "session",
        "message": message,
    })
}

fn fetch_workspaces_message_with_subscription(request_id: &str, subscription_id: &str) -> Value {
    json!({
        "type": "session",
        "message": {
            "type": "fetch_workspaces_request",
            "requestId": request_id,
            "subscribe": { "subscriptionId": subscription_id },
        },
    })
}

async fn create_workspace_and_wait(
    client: &mut ClientWebSocket,
    request_id: &str,
    path: &str,
) -> Box<WorkspaceCreateResponsePayload> {
    send_create_and_wait(client, create_workspace_message(request_id, path)).await
}

async fn send_create_and_wait(
    client: &mut ClientWebSocket,
    message: Value,
) -> Box<WorkspaceCreateResponsePayload> {
    send_json(client, message).await;
    loop {
        match receive_outbound(client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceCreateResponse { payload },
            } => return payload,
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceUpdate { .. },
            } => {}
            other => panic!("unexpected frame while creating: {other:?}"),
        }
    }
}

async fn subscribe_with_id(client: &mut ClientWebSocket, request_id: &str, subscription_id: &str) {
    send_json(
        client,
        fetch_workspaces_message_with_subscription(request_id, subscription_id),
    )
    .await;
    match receive_outbound(client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => {
            assert_eq!(payload.request_id, request_id);
            assert_eq!(
                payload.subscription_id.as_value().map(String::as_str),
                Some(subscription_id),
                "subscribed fetch must echo the requested subscription id"
            );
        }
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    }
}

async fn release_subscription(
    client: &mut ClientWebSocket,
    request_id: &str,
    subscription_id: &str,
) {
    send_json(
        client,
        json!({
            "type": "session",
            "message": {
                "type": "subscription.release.request",
                "requestId": request_id,
                "subscriptionId": subscription_id,
            },
        }),
    )
    .await;
    match receive_outbound(client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::SubscriptionReleaseResponse { payload },
        } => {
            assert_eq!(payload.request_id, request_id);
            assert_eq!(payload.subscription_id.as_str(), subscription_id);
        }
        other => panic!("expected subscription.release.response, received {other:?}"),
    }
}

fn rewind_creation_receipt_to_workspace_ready(home: &TempDir) {
    let creations = home.path().join("creations");
    let receipt_path = fs::read_dir(&creations)
        .expect("creations directory should exist")
        .map(|entry| entry.expect("creation entry").path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension.to_str() == Some("json"))
        })
        .expect("a creation receipt should exist");
    let text = fs::read_to_string(&receipt_path).expect("creation receipt should be readable");
    let mut receipt: Value = serde_json::from_str(&text).expect("creation receipt JSON");
    *receipt
        .pointer_mut("/snapshot/phase")
        .expect("creation receipt phase") = json!("workspace_ready");
    fs::write(
        &receipt_path,
        serde_json::to_string_pretty(&receipt).expect("creation receipt serialization"),
    )
    .expect("creation receipt should be writable");
}

fn mark_committed_workspace_record(home: &TempDir) {
    let path = home.path().join("projects").join("workspaces.json");
    let text = fs::read_to_string(&path).expect("workspace registry should be readable");
    let mut records: Value = serde_json::from_str(&text).expect("workspace registry JSON");
    records[0]["title"] = json!("sentinel committed title");
    fs::write(
        &path,
        serde_json::to_string_pretty(&records).expect("workspace registry serialization"),
    )
    .expect("workspace registry should be writable");
}

async fn shutdown_cleanly(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("daemon shutdown should succeed");
}

fn read_workspaces_file(home: &TempDir) -> Value {
    let path = home.path().join("projects").join("workspaces.json");
    let text = fs::read_to_string(&path).expect("workspaces.json should exist");
    serde_json::from_str(&text).expect("workspaces.json should be valid JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_directory_workspace_responds_and_persists_records() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    send_json(
        &mut client,
        create_workspace_message("create-1", &workspace_dir.path().to_string_lossy()),
    )
    .await;

    // The causal unframed workspace_update precedes the response because the
    // creating connection holds no subscription.
    let mut response = None;
    let mut saw_causal_update = false;
    while response.is_none() {
        match receive_outbound(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceUpdate { payload },
            } => {
                if let WorkspaceUpdateKind::Upsert {
                    subscription_id, ..
                } = &*payload
                {
                    assert!(
                        subscription_id.is_none(),
                        "causal update must not carry a subscription id"
                    );
                    saw_causal_update = true;
                }
            }
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceCreateResponse { payload },
            } => response = Some(payload),
            other => panic!("unexpected frame while creating: {other:?}"),
        }
    }
    assert!(
        saw_causal_update,
        "foreground creation must emit the causal workspace_update"
    );

    let response = response.expect("response present");
    assert_eq!(response.request_id, "create-1");
    assert!(response.error.is_null(), "creation error must be null");
    let workspace = response
        .workspace
        .as_option()
        .expect("workspace must be present");
    assert!(workspace.id.starts_with("wks_"));
    assert_eq!(
        workspace.workspace_directory,
        workspace_dir.path().to_string_lossy().as_ref()
    );
    assert_eq!(workspace.status, paseo_protocol::WorkspaceStatus::Done);
    let creation = response.creation.expect("creation snapshot present");
    assert_eq!(
        creation.phase,
        paseo_protocol::CreationPhase::Completed,
        "creation must complete"
    );
    assert_eq!(
        creation.workspace_id.as_option().map(String::as_str),
        Some(workspace.id.as_str())
    );

    // Persisted workspace record in the temp home.
    let records = read_workspaces_file(&home);
    let records = records.as_array().expect("workspace records array");
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["workspaceId"], json!(workspace.id));
    assert_eq!(
        record["cwd"],
        json!(workspace_dir.path().to_string_lossy().as_ref())
    );
    assert_eq!(record["archivedAt"], json!(null));
    assert!(
        record["createdAt"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "createdAt must be an ISO string"
    );

    // A project record joins the workspace.
    let projects_text = fs::read_to_string(home.path().join("projects").join("projects.json"))
        .expect("projects.json should exist");
    let projects: Value = serde_json::from_str(&projects_text).expect("projects JSON");
    let projects = projects.as_array().expect("project records array");
    assert_eq!(projects.len(), 1);
    assert_eq!(
        projects[0]["projectId"].as_str(),
        Some(record["projectId"].as_str().expect("projectId"))
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_lists_created_workspace() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    send_json(
        &mut client,
        create_workspace_message("create-1", &workspace_dir.path().to_string_lossy()),
    )
    .await;
    let mut workspace_id = None;
    while workspace_id.is_none() {
        match receive_outbound(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceCreateResponse { payload },
            } => {
                workspace_id = payload
                    .workspace
                    .as_option()
                    .map(|workspace| workspace.id.clone());
            }
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceUpdate { .. },
            } => {}
            other => panic!("unexpected frame while creating: {other:?}"),
        }
    }
    let workspace_id = workspace_id.expect("created workspace id");

    send_json(&mut client, fetch_workspaces_message("fetch-1", false)).await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => {
            assert_eq!(payload.request_id, "fetch-1");
            assert!(
                payload.subscription_id.is_missing(),
                "unsubscribed fetch must omit subscriptionId"
            );
            assert_eq!(payload.entries.len(), 1);
            assert_eq!(payload.entries[0].id, workspace_id);
            assert!(!payload.page_info.has_more);
            assert!(payload.page_info.next_cursor.is_null());
            assert!(payload.page_info.prev_cursor.is_null());
        }
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribed_connection_receives_workspace_update_for_other_connection_create() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;

    let mut subscriber = connect_with_hello(&handle).await;
    send_json(&mut subscriber, fetch_workspaces_message("fetch-sub", true)).await;
    let subscription_id = match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => match &payload.subscription_id {
            paseo_protocol::OptionalNullable::Value(id) => id.clone(),
            other => panic!("expected a subscription id, received {other:?}"),
        },
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    };

    let mut creator = connect_with_hello(&handle).await;
    send_json(
        &mut creator,
        create_workspace_message("create-sub", &workspace_dir.path().to_string_lossy()),
    )
    .await;

    // The subscriber receives the fanned-out upsert tagged with its
    // subscription id.
    match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceUpdate { payload },
        } => match &*payload {
            WorkspaceUpdateKind::Upsert {
                subscription_id: frame_subscription,
                workspace,
                ..
            } => {
                assert_eq!(
                    frame_subscription.as_deref(),
                    Some(subscription_id.as_str())
                );
                assert_eq!(
                    workspace.workspace_directory,
                    workspace_dir.path().to_string_lossy().as_ref()
                );
            }
            other => panic!("expected an upsert update, received {other:?}"),
        },
        other => panic!("expected workspace_update, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn released_subscription_stops_workspace_updates() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let first_dir = tempfile::tempdir().expect("first workspace directory");
    let second_dir = tempfile::tempdir().expect("second workspace directory");
    let handle = start_test_daemon(&home).await;

    let mut subscriber = connect_with_hello(&handle).await;
    send_json(&mut subscriber, fetch_workspaces_message("fetch-sub", true)).await;
    let subscription_id = match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => match &payload.subscription_id {
            paseo_protocol::OptionalNullable::Value(id) => id.clone(),
            other => panic!("expected a subscription id, received {other:?}"),
        },
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    };

    // Sanity: an update arrives while subscribed.
    let mut creator = connect_with_hello(&handle).await;
    send_json(
        &mut creator,
        create_workspace_message("create-one", &first_dir.path().to_string_lossy()),
    )
    .await;
    match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceUpdate { .. },
        } => {}
        other => panic!("expected workspace_update while subscribed, received {other:?}"),
    }

    // Release the subscription.
    send_json(
        &mut subscriber,
        json!({
            "type": "session",
            "message": {
                "type": "subscription.release.request",
                "requestId": "release-1",
                "subscriptionId": subscription_id,
            },
        }),
    )
    .await;
    match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::SubscriptionReleaseResponse { payload },
        } => {
            assert_eq!(payload.subscription_id, subscription_id);
        }
        other => panic!("expected subscription.release.response, received {other:?}"),
    }

    // A second creation must no longer reach the released subscriber. Wait
    // for the creator's own response first: at that point any fanout frame
    // would already be queued on the subscriber connection.
    send_json(
        &mut creator,
        create_workspace_message("create-two", &second_dir.path().to_string_lossy()),
    )
    .await;
    loop {
        match receive_outbound(&mut creator).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceCreateResponse { .. },
            } => break,
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceUpdate { .. },
            } => {}
            other => panic!("unexpected frame on creator connection: {other:?}"),
        }
    }

    let unexpected = timeout(NEGATIVE_TIMEOUT, async {
        loop {
            match receive_outbound(&mut subscriber).await {
                WSOutboundMessage::Session {
                    message: SessionOutboundMessage::WorkspaceUpdate { payload },
                } => {
                    if matches!(&*payload, WorkspaceUpdateKind::Upsert { .. }) {
                        panic!("released subscription must not receive workspace_update");
                    }
                }
                _ => continue,
            }
        }
    })
    .await;
    assert!(
        unexpected.is_err(),
        "no workspace_update may arrive after release"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_workspace_key_replays_across_request_ids_and_restart() {
    let home = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;
    let mut frame = create_workspace_message("invalid", &directory.path().to_string_lossy());
    frame["message"]["idempotencyKey"] = json!("");
    send_json(&mut client, frame.clone()).await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "invalid");
            // v0.20.3 classifies session validation failures with requestId this way.
            assert_eq!(payload.code.as_deref(), Some("unknown_schema"));
        }
        other => panic!("expected validation error, received {other:?}"),
    }

    frame["message"]["idempotencyKey"] = json!("shared-key");
    frame["message"]["requestId"] = json!("first");
    let first = send_create_and_wait(&mut client, frame.clone()).await;
    assert!(first.workspace.as_option().is_some());
    shutdown_cleanly(handle).await;

    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;
    frame["message"]["requestId"] = json!("retry");
    let retry = send_create_and_wait(&mut client, frame.clone()).await;
    assert_eq!(retry.request_id, "retry");
    assert!(retry.error.is_null());
    assert_eq!(retry.workspace, first.workspace);

    frame["message"]["requestId"] = json!("different-intent");
    frame["message"]["title"] = json!("Changed");
    send_json(&mut client, frame).await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "different-intent");
            assert_eq!(
                payload.code.as_deref(),
                Some("workspace_request_key_conflict")
            );
        }
        other => panic!("expected receipt conflict, received {other:?}"),
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_ready_receipt_retry_after_restart_reuses_workspace_without_rewrite() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    let first = create_workspace_and_wait(
        &mut client,
        "create-resume",
        &workspace_dir.path().to_string_lossy(),
    )
    .await;
    let workspace_id = first
        .workspace
        .as_option()
        .expect("first creation must return a workspace")
        .id
        .clone();

    shutdown_cleanly(handle).await;
    rewind_creation_receipt_to_workspace_ready(&home);
    mark_committed_workspace_record(&home);
    let registry_path = home.path().join("projects").join("workspaces.json");
    let registry_before = fs::read_to_string(&registry_path).expect("workspace registry");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;
    let retry = create_workspace_and_wait(
        &mut client,
        "create-resume",
        &workspace_dir.path().to_string_lossy(),
    )
    .await;

    assert!(retry.error.is_null(), "retry must complete successfully");
    assert_eq!(
        retry
            .workspace
            .as_option()
            .expect("retry must return a workspace")
            .id
            .as_str(),
        workspace_id.as_str()
    );
    let creation = retry.creation.as_ref().expect("retry creation snapshot");
    assert_eq!(creation.phase, paseo_protocol::CreationPhase::Completed);
    assert_eq!(
        creation.workspace_id.as_option().map(String::as_str),
        Some(workspace_id.as_str())
    );

    let records = read_workspaces_file(&home);
    let records = records.as_array().expect("workspace records array");
    assert_eq!(records.len(), 1, "retry must not provision a duplicate");
    assert_eq!(records[0]["workspaceId"], json!(workspace_id.as_str()));
    assert_eq!(
        fs::read_to_string(&registry_path).expect("workspace registry"),
        registry_before,
        "retry must complete the receipt without rewriting the workspace record"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshed_same_subscription_id_keeps_receiving_workspace_updates() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;

    let mut subscriber = connect_with_hello(&handle).await;
    subscribe_with_id(&mut subscriber, "fetch-initial", "shared-workspaces").await;
    subscribe_with_id(&mut subscriber, "fetch-refresh", "shared-workspaces").await;

    let mut creator = connect_with_hello(&handle).await;
    create_workspace_and_wait(
        &mut creator,
        "create-after-refresh",
        &workspace_dir.path().to_string_lossy(),
    )
    .await;

    match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceUpdate { payload },
        } => match &*payload {
            WorkspaceUpdateKind::Upsert {
                subscription_id,
                workspace,
                ..
            } => {
                assert_eq!(subscription_id.as_deref(), Some("shared-workspaces"));
                assert_eq!(
                    workspace.workspace_directory,
                    workspace_dir.path().to_string_lossy().as_ref()
                );
            }
            other => panic!("expected an upsert update, received {other:?}"),
        },
        other => panic!("expected workspace_update, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_subscription_id_on_two_connections_release_one_keeps_the_other() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;

    let mut first = connect_with_hello(&handle).await;
    let mut second = connect_with_hello(&handle).await;
    subscribe_with_id(&mut first, "fetch-first", "shared-workspaces").await;
    subscribe_with_id(&mut second, "fetch-second", "shared-workspaces").await;
    release_subscription(&mut first, "release-first", "shared-workspaces").await;

    let mut creator = connect_with_hello(&handle).await;
    create_workspace_and_wait(
        &mut creator,
        "create-after-release",
        &workspace_dir.path().to_string_lossy(),
    )
    .await;

    match receive_outbound(&mut second).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceUpdate { payload },
        } => match &*payload {
            WorkspaceUpdateKind::Upsert {
                subscription_id,
                workspace,
                ..
            } => {
                assert_eq!(subscription_id.as_deref(), Some("shared-workspaces"));
                assert_eq!(
                    workspace.workspace_directory,
                    workspace_dir.path().to_string_lossy().as_ref()
                );
            }
            other => panic!("expected an upsert update, received {other:?}"),
        },
        other => panic!("expected workspace_update, received {other:?}"),
    }

    let unexpected = timeout(NEGATIVE_TIMEOUT, async {
        loop {
            match receive_outbound(&mut first).await {
                WSOutboundMessage::Session {
                    message: SessionOutboundMessage::WorkspaceUpdate { payload },
                } => {
                    if matches!(&*payload, WorkspaceUpdateKind::Upsert { .. }) {
                        panic!("released connection must not receive workspace_update");
                    }
                }
                _ => continue,
            }
        }
    })
    .await;
    assert!(
        unexpected.is_err(),
        "no workspace_update may arrive on the released connection"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nonexistent_directory_receives_rpc_error() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    let missing = home.path().join("definitely-missing");
    send_json(
        &mut client,
        create_workspace_message("create-missing", &missing.to_string_lossy()),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "create-missing");
            assert_eq!(payload.code.as_deref(), Some("directory_not_found"));
            assert!(payload.error.contains("Directory not found"));
        }
        other => panic!("expected rpc_error, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn change_request_worktree_source_receives_mvp_unsupported_rpc_error() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "workspace.create.request",
                "requestId": "create-worktree",
                "source": {
                    "kind": "worktree",
                    "cwd": workspace_dir.path().to_string_lossy(),
                    "githubPrNumber": 12,
                },
            },
        }),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "create-worktree");
            assert_eq!(payload.code.as_deref(), Some("mvp_unsupported"));
            assert!(payload.error.contains("not supported by paseo-rs MVP"));
        }
        other => panic!("expected rpc_error, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_workspace_registry_surfaces_error_and_stays_untouched() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let registry_dir = home.path().join("projects");
    fs::create_dir_all(&registry_dir).expect("registry directory");
    let registry_file = registry_dir.join("workspaces.json");
    let malformed = "{ not valid json!!!";
    fs::write(&registry_file, malformed).expect("seed malformed registry");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;

    send_json(&mut client, fetch_workspaces_message("fetch-broken", false)).await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "fetch-broken");
            assert_eq!(payload.code.as_deref(), Some("fetch_workspaces_failed"));
        }
        other => panic!("expected rpc_error, received {other:?}"),
    }

    assert_eq!(
        fs::read_to_string(&registry_file).expect("registry file still present"),
        malformed,
        "a malformed registry file must never be overwritten"
    );

    shutdown_cleanly(handle).await;
}

/// A source that advertises the `owned_subscriptions` capability, as the
/// upstream modern client and the Rust client do.
async fn connect_modern(handle: &DaemonHandle) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let (mut client, _) = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed");
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "workspace-modern-test",
            "clientType": "browser",
            "protocolVersion": 1,
            "capabilities": { "owned_subscriptions": true },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(
                payload
                    .features
                    .as_ref()
                    .and_then(|features| features.get("ownedSubscriptions")),
                Some(&json!(true)),
                "server_info must advertise host-owned subscriptions"
            );
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }
    client
}

/// The next `rpc_error`, skipping the activity log upstream also emits.
async fn receive_rpc_error(client: &mut ClientWebSocket) -> paseo_protocol::RpcErrorPayload {
    loop {
        match receive_outbound(client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::RpcError { payload },
            } => return *payload,
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::ActivityLog { .. },
            } => {}
            other => panic!("expected rpc_error, received {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modern_sources_cannot_choose_subscription_ids() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_modern(&handle).await;

    send_json(
        &mut client,
        fetch_workspaces_message_with_subscription("fetch-chosen", "client-chosen"),
    )
    .await;
    let rejected = receive_rpc_error(&mut client).await;
    assert_eq!(rejected.request_id, "fetch-chosen");
    assert_eq!(
        rejected.request_type.as_deref(),
        Some("fetch_workspaces_request")
    );
    assert_eq!(
        rejected.error,
        "Request failed: Subscription IDs are assigned by the host"
    );
    assert_eq!(rejected.code.as_deref(), Some("handler_error"));

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "fetch_agents_request",
                "requestId": "agents-chosen",
                "subscribe": { "subscriptionId": "client-chosen" },
            },
        }),
    )
    .await;
    let rejected = receive_rpc_error(&mut client).await;
    assert_eq!(rejected.request_id, "agents-chosen");
    assert_eq!(
        rejected.request_type.as_deref(),
        Some("fetch_agents_request")
    );
    assert_eq!(
        rejected.error,
        "Request failed: Subscription IDs are assigned by the host"
    );

    send_json(&mut client, fetch_workspaces_message("", true)).await;
    let rejected = receive_rpc_error(&mut client).await;
    assert_eq!(rejected.request_id, "");
    assert_eq!(
        rejected.error,
        "Request failed: Owned subscriptions require a requestId"
    );

    // The rejections leave the connection usable.
    send_json(&mut client, fetch_workspaces_message("fetch-after", false)).await;
    loop {
        match receive_outbound(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
            } => {
                assert_eq!(payload.request_id, "fetch-after");
                break;
            }
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::ActivityLog { .. },
            } => {}
            other => panic!("expected fetch_workspaces_response, received {other:?}"),
        }
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modern_sources_receive_updates_under_the_host_assigned_id() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let workspace_dir = tempfile::tempdir().expect("temp workspace directory");
    let handle = start_test_daemon(&home).await;

    let mut subscriber = connect_modern(&handle).await;
    send_json(
        &mut subscriber,
        fetch_workspaces_message("fetch-owned", true),
    )
    .await;
    let subscription_id = match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => {
            assert_eq!(payload.request_id, "fetch-owned");
            payload
                .subscription_id
                .as_value()
                .cloned()
                .expect("the host assigns a subscription id")
        }
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    };
    assert!(
        uuid::Uuid::parse_str(&subscription_id).is_ok(),
        "host-assigned subscription ids are UUIDs: {subscription_id}"
    );

    let mut creator = connect_with_hello(&handle).await;
    create_workspace_and_wait(
        &mut creator,
        "create-owned",
        &workspace_dir.path().to_string_lossy(),
    )
    .await;
    match receive_outbound(&mut subscriber).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceUpdate { payload },
        } => match &*payload {
            WorkspaceUpdateKind::Upsert {
                subscription_id: update_subscription,
                ..
            } => assert_eq!(update_subscription.as_ref(), Some(&subscription_id)),
            other => panic!("expected an upsert update, received {other:?}"),
        },
        other => panic!("expected workspace_update, received {other:?}"),
    }

    release_subscription(&mut subscriber, "release-owned", &subscription_id).await;
    let second_dir = tempfile::tempdir().expect("second temp workspace directory");
    create_workspace_and_wait(
        &mut creator,
        "create-after-owned-release",
        &second_dir.path().to_string_lossy(),
    )
    .await;
    let unexpected = timeout(NEGATIVE_TIMEOUT, receive_outbound(&mut subscriber)).await;
    assert!(
        unexpected.is_err(),
        "a released owned subscription must not receive updates: {unexpected:?}"
    );

    shutdown_cleanly(handle).await;
}

async fn directory_page(
    client: &mut ClientWebSocket,
    options: Value,
) -> Box<paseo_protocol::FetchWorkspacesResponsePayload> {
    let mut request = fetch_workspaces_message("directory", false);
    request["message"]
        .as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    send_json(client, request).await;
    match receive_outbound(client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => payload,
        other => panic!("expected workspace page, got {other:?}"),
    }
}

fn directory_fixture() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let projects = home.path().join("projects");
    fs::create_dir_all(&projects).unwrap();
    let rows: Vec<_> = [
        ("a", "/repo", "2025", "needle"),
        ("z", "/repo/sub", "2024", "pinneedle"),
        ("hidden", "/repo-other", "2026", "needle"),
    ].into_iter().map(|(id, cwd, year, label)| json!({
        "workspaceId": id, "projectId": "project", "cwd": cwd, "kind": "directory",
        "displayName": id, "background": id == "hidden", "labels": [label],
        "metadata": {"issues": [{"summary": "roadmap"}]},
        "createdAt": "2023-01-01T00:00:00.000Z", "updatedAt": format!("{year}-01-01T00:00:00.000Z"),
        "archivedAt": null
    })).collect();
    fs::write(
        projects.join("workspaces.json"),
        serde_json::to_vec(&rows).unwrap(),
    )
    .unwrap();
    home
}

#[tokio::test]
async fn directory_filters_cwd_background_and_search_rank() {
    let home = directory_fixture();
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;
    let page = directory_page(
        &mut client,
        json!({"includeBackground": true, "filter":{"cwd":" /repo "}}),
    )
    .await;
    assert_eq!(
        page.entries
            .iter()
            .map(|w| w.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "z"]
    );
    for (query, count) in [("  hidden  ", 1), ("HIDDEN", 0), ("roadmap", 2)] {
        let page = directory_page(&mut client, json!({"filter":{"query":query}})).await;
        assert_eq!(page.entries.len(), count, "{query}");
    }
    let page = directory_page(
        &mut client,
        json!({"filter":{"query":"needle"}, "page":{"limit":1}, "sort":[]}),
    )
    .await;
    assert_eq!(page.entries[0].id, "a");
    let cursor = page.page_info.next_cursor.as_option().unwrap();
    // The boundary row is no longer in the filtered set.
    let next = directory_page(&mut client, json!({"filter":{"query":"needle roadmap","cwd":"/repo/sub"}, "page":{"limit":1,"cursor":cursor}})).await;
    assert_eq!(next.entries[0].id, "z");
    assert!(!next.page_info.has_more);
    let mut request = fetch_workspaces_message("changed", false);
    request["message"]["page"] = json!({"limit":1,"cursor":cursor});
    request["message"]["filter"] = json!({"query":"   "});
    send_json(&mut client, request).await;
    let error = receive_rpc_error(&mut client).await;
    assert_eq!(error.code.as_deref(), Some("invalid_cursor"));
    assert_eq!(
        error.error,
        "fetch_workspaces cursor does not match current sort"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn directory_pages_by_latest_human_message_including_archived_agents() {
    use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
    use paseo_core::storage_json::OptionalNullable;

    let home = directory_fixture();
    let storage = AgentStorage::new(home.path().join("agents"));
    let latest = "2026-02-01T00:00:00.000Z";
    for (id, stamp) in [
        ("active", "2024-01-01T00:00:00.000Z"),
        ("archived", latest),
        ("internal", "2027-01-01T00:00:00.000Z"),
        ("background", "2028-01-01T00:00:00.000Z"),
    ] {
        let mut agent = StoredAgentRecord::minimal(id, "claude", "/repo/sub", stamp);
        agent.workspace_id = Some("z".into());
        agent.last_user_message_at = OptionalNullable::Value(stamp.into());
        if id == "archived" {
            agent.archived_at = OptionalNullable::Value(stamp.into());
        }
        agent.internal = Some(id == "internal");
        agent.background = Some(id == "background");
        storage.upsert(agent).unwrap();
    }
    storage.flush().unwrap();
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(&handle).await;
    for mut options in [
        json!({}),
        json!({"sort":[{"key":"activity_at","direction":"desc"}]}),
    ] {
        options["page"] = json!({"limit":1});
        let page = directory_page(&mut client, options.clone()).await;
        assert_eq!(page.entries[0].id, "z");
        assert_eq!(
            page.entries[0]
                .last_user_message_at
                .as_value()
                .map(String::as_str),
            Some(latest)
        );
        options["page"]["cursor"] = json!(page.page_info.next_cursor);
        let next = directory_page(&mut client, options).await;
        assert_eq!(next.entries[0].id, "a");
        assert!(!next.page_info.has_more);
    }
    let ranked = directory_page(&mut client, json!({"filter":{"query":"needle"}})).await;
    assert_eq!(ranked.entries[0].id, "a");

    directory_page(
        &mut client,
        json!({"filter":{"cwd":"/repo/sub"},"subscribe":{}}),
    )
    .await;
    // A sibling update must not appear before the matching upsert.
    for id in ["a", "z"] {
        send_json(&mut client, json!({"type":"session","message":{
            "type":"workspace.title.set.request","workspaceId":id,"requestId":id,"title":"renamed"
        }})).await;
        assert!(matches!(
            receive_outbound(&mut client).await,
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::WorkspaceTitleSetResponse { .. }
            }
        ));
    }
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::WorkspaceUpdate { payload },
    } = receive_outbound(&mut client).await
    else {
        panic!("expected workspace update")
    };
    let WorkspaceUpdateKind::Upsert { workspace, .. } = *payload else {
        panic!("expected upsert")
    };
    assert_eq!(workspace.id, "z");
    assert_eq!(
        workspace
            .last_user_message_at
            .as_value()
            .map(String::as_str),
        Some(latest)
    );
    shutdown_cleanly(handle).await;
}
