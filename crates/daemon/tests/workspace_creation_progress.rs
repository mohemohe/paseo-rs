#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

const CREATE: &str = "workspace.create.response";
const UPDATE: &str = "workspace.create.update";
const SUBSCRIBE: &str = "creation.subscribe.response";

fn observe(key: &str) -> Value {
    json!({"type":"creation.subscribe.request","kind":"workspace","idempotencyKey":key})
}

fn progress(client: &Client) -> Vec<&Value> {
    client
        .events
        .iter()
        .filter(|event| event["type"] == UPDATE)
        .map(|event| &event["payload"])
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_prompt_emits_each_persisted_revision_before_the_reply() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required integration test fixture");
    std::fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let id = "wks_0123456789abcdef";
    let result = creator.request(json!({
        "type":"workspace.create.request","requestId":"implicit-key","subscribe":true,"workspaceId":id,
        "source":{"kind":"directory","path":dir.path()},
        "agent":{"config":{"provider":"claude","cwd":dir.path()},"initialPrompt":"hello"}
    }),CREATE).await;
    assert_eq!(result["error"], Value::Null, "{result}");
    assert_eq!(result["workspace"]["id"], id);
    let frames = progress(&creator);
    let phases = [
        "accepted",
        "workspace_ready",
        "agent_ready",
        "prompt_started",
        "completed",
    ];
    assert_eq!(frames.len(), phases.len(), "{frames:?}");
    for (revision, phase) in phases.iter().enumerate() {
        let frame = frames[revision];
        assert_eq!(frame["kind"], "workspace");
        assert_eq!(frame["workspaceId"], id);
        assert_eq!(frame["idempotencyKey"], "implicit-key");
        assert_eq!(frame["revision"], revision);
        assert_eq!(frame["phase"], *phase);
        assert!(frame.get("subscriptionId").is_none());
    }
    assert_eq!(frames[4], &result["creation"]);
    let mut observer = Client::connect(&daemon, None).await;
    let reply = observer.request(observe("implicit-key"), SUBSCRIBE).await;
    assert!(reply["subscriptionId"].is_string());
    assert_eq!(reply["snapshot"], result["creation"]);
    assert_eq!(reply["error"], Value::Null);
    let fetched = observer
        .request(
            json!({"type":"fetch_workspace_request","workspaceId":id}),
            "fetch_workspace_response",
        )
        .await;
    assert_eq!(fetched["workspace"]["id"], id);
    assert!(progress(&observer).is_empty());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn completed_replay_sends_the_stored_snapshot_only_to_the_retrying_operation() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let mut request = json!({
        "type":"workspace.create.request","idempotencyKey":"replay",
        "source":{"kind":"directory","path":dir.path()}
    });
    let result = creator.request(request.clone(), CREATE).await;
    assert_eq!(result["creation"]["phase"], "completed");
    let mut observer = Client::connect(&daemon, None).await;
    let stored = observer.request(observe("replay"), SUBSCRIBE).await;
    assert_eq!(stored["snapshot"], result["creation"]);
    request["subscribe"] = json!(true);
    let retry = creator.request(request, CREATE).await;
    assert_eq!(retry["creation"], result["creation"]);
    assert_eq!(progress(&creator), vec![&result["creation"]]);
    observer.request(observe("replay"), SUBSCRIBE).await;
    assert!(progress(&observer).is_empty());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_receipts_are_nullable_and_only_live_subscriptions_receive_updates() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let mut observer =
        Client::connect(&daemon, Some(json!(["workspace.read", "workspace.manage"]))).await;
    let lookup = reader.request(observe("future"), SUBSCRIBE).await;
    assert!(lookup["subscriptionId"].is_string());
    assert_eq!(lookup.get("snapshot"), Some(&Value::Null));
    let mut creator = Client::connect(&daemon, None).await;
    let mut once = observe("future");
    once["subscribe"] = json!(false);
    for kind in ["workspace", "agent"] {
        let mut query = once.clone();
        query["kind"] = json!(kind);
        let reply = observer.request(query, SUBSCRIBE).await;
        assert_eq!(reply.get("snapshot"), Some(&Value::Null));
        assert_eq!(reply.get("error"), Some(&Value::Null));
        assert!(reply.get("subscriptionId").is_none());
    }
    let released = observer.request(observe("future"), SUBSCRIBE).await;
    observer.request(json!({"type":"subscription.release.request","subscriptionId":released["subscriptionId"]}),"subscription.release.response").await;
    let live = observer.request(observe("future"), SUBSCRIBE).await;
    assert!(live["subscriptionId"].is_string());
    assert_eq!(live["snapshot"], Value::Null);
    let result = creator.request(json!({
        "type":"workspace.create.request","idempotencyKey":"future","source":{"kind":"directory","path":dir.path()}
    }),CREATE).await;
    assert_eq!(result["creation"]["phase"], "completed");
    assert!(progress(&creator).is_empty());
    for (revision, phase) in ["accepted", "workspace_ready", "completed"]
        .iter()
        .enumerate()
    {
        let frame = observer.event(UPDATE).await;
        assert_eq!(frame["subscriptionId"], live["subscriptionId"]);
        assert_eq!(frame["revision"], revision);
        assert_eq!(frame["phase"], *phase);
    }
    let stored = reader.request(once, SUBSCRIBE).await;
    assert!(progress(&reader).is_empty());
    assert_eq!(stored["snapshot"], result["creation"]);
    assert!(stored.get("subscriptionId").is_none());
    assert!(progress(&observer).is_empty());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_workspace_can_be_observed_and_retried_from_the_next_revision() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("missing");
    let daemon = start(home.path()).await;
    let mut creator = Client::connect(&daemon, None).await;
    let mut observer = Client::connect(&daemon, None).await;
    let mut request = json!({"type":"workspace.create.request","subscribe":true,
        "idempotencyKey":"retry","source":{"kind":"directory","path":dir}});
    let failure = creator.request(request.clone(), CREATE).await;
    assert_eq!(failure["workspace"], Value::Null);
    assert_eq!(failure["errorCode"], "directory_not_found");
    assert_eq!(failure["creation"]["failedStage"], "workspace");
    assert_eq!(failure["creation"]["outcomeUnknown"], false);
    assert_eq!(failure["creation"]["phase"], "failed");
    let frames = progress(&creator);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["phase"], "accepted");
    assert_eq!(frames[1], &failure["creation"]);
    let reply = observer.request(observe("retry"), SUBSCRIBE).await;
    assert_eq!(reply["snapshot"], failure["creation"]);
    std::fs::create_dir(&dir).unwrap();
    request["subscribe"] = json!(false);
    let retry = creator.request(request, CREATE).await;
    assert_eq!(retry["creation"]["phase"], "completed", "{retry}");
    assert_eq!(retry["workspace"]["id"], failure["creation"]["workspaceId"]);
    for (revision, phase) in [(2, "accepted"), (3, "workspace_ready"), (4, "completed")] {
        let update = observer.event(UPDATE).await;
        assert_eq!(update["subscriptionId"], reply["subscriptionId"]);
        assert_eq!(update["revision"], revision);
        assert_eq!(update["phase"], phase);
    }
    assert_eq!(progress(&creator).len(), 2);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_missing_source_is_a_retryable_worktree_prep_failure() {
    let home = tempfile::tempdir().unwrap();
    let plain = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for (source, code, unknown) in [
        (json!({"kind":"worktree"}), "source_required", false),
        (
            json!({"kind":"worktree","cwd":plain.path(),"worktreeSlug":"feature-x"}),
            "unknown",
            true,
        ),
    ] {
        let failure = client
            .request(
                json!({"type":"workspace.create.request","source":source}),
                CREATE,
            )
            .await;
        assert_eq!(failure["errorCode"], code, "{failure}");
        assert_eq!(failure["creation"]["phase"], "failed");
        assert_eq!(failure["creation"]["failedStage"], "workspace");
        assert_eq!(failure["creation"]["outcomeUnknown"], unknown);
    }
    daemon.shutdown().await.unwrap();
}
