//! Attention delivery and persistence on a disposable offline daemon.

use crate::fake_claude;
use std::{fs, path::Path, sync::Arc, time::Duration};

use crate::workspace_rpc::{Client, offline, start};
use paseo_daemon::{PushNotification, PushSender, start_daemon_with_push_sender};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{sync::mpsc, time::timeout};

const ATTENTION: &str = "agent_attention_required";

fn configured_home() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("required integration test fixture");
    fs::write(
        home.path().join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    home
}

trait AttentionClient {
    async fn create(&mut self, dir: &Path, script: &str, workspace: Option<&Value>) -> Value;
    async fn prompt(&mut self, agent: &Value);
    async fn subscribe(&mut self, notifications: bool) -> Value;
    async fn heartbeat(&mut self, focused: Value, visible: bool);
    async fn clear(&mut self, ids: Value) -> Value;
    async fn unread(&mut self, id: &Value) -> Value;
}

impl AttentionClient for Client {
    async fn create(&mut self, dir: &Path, script: &str, workspace: Option<&Value>) -> Value {
        let mut request = json!({
            "type":"agent.create.request","config":{"provider":"claude","cwd":dir},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
        });
        if let Some(id) = workspace {
            request["workspaceId"] = id.clone();
        }
        let created = self.request(request, "agent.create.response").await;
        assert!(created["agent"]["id"].is_string(), "{created}");
        created["agent"].clone()
    }

    async fn prompt(&mut self, agent: &Value) {
        let ack = self
            .request(
                json!({"type":"send_agent_message_request","agentId":agent["id"],"text":"Hello"}),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(ack["accepted"], true, "{ack}");
    }

    async fn subscribe(&mut self, notifications: bool) -> Value {
        let reply = self.request(
            json!({"type":"session.events.set_subscription.request","events":[ATTENTION],"notifications":notifications}),
            "session.events.set_subscription.response",
        ).await;
        assert!(reply["subscriptionId"].is_string(), "{reply}");
        reply["subscriptionId"].clone()
    }

    async fn heartbeat(&mut self, focused: Value, visible: bool) {
        self.send_session(json!({
            "type":"client_heartbeat","deviceType":"web","focusedAgentId":focused,
            "lastActivityAt":"2099-01-01T09:00:00.000+0900","appVisible":visible
        }))
        .await;
        self.request(
            json!({"type":"fetch_agents_request"}),
            "fetch_agents_response",
        )
        .await;
    }

    async fn clear(&mut self, ids: Value) -> Value {
        let response = self
            .request(
                json!({"type":"clear_agent_attention","agentId":ids}),
                "clear_agent_attention_response",
            )
            .await;
        assert_eq!(response["agentId"], ids);
        response["agents"].clone()
    }

    async fn unread(&mut self, id: &Value) -> Value {
        self.request(
            json!({"type":"fetch_agent_request","agentId":id}),
            "fetch_agent_response",
        )
        .await["agent"]["requiresAttention"]
            .clone()
    }
}

#[tokio::test]
async fn finish_notifies_one_owned_subscription_and_reaches_legacy_directory() {
    let home = configured_home();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_options(&daemon, None, true).await;
    assert_eq!(info["features"]["pushTokenRevocation"], true);
    assert_eq!(info["features"]["pushNotificationPreferences"], true);
    assert_eq!(info["features"]["pushNotificationHidePreviews"], true);
    let agent = client.create(dir.path(), "metrics", None).await;
    let execute = Some(json!(["hub.execute"]));
    let mut observer = Client::connect(&daemon, execute.clone()).await;
    let observer_id = observer.subscribe(true).await;
    let (mut legacy, _) = Client::connect_with_options(&daemon, execute, false).await;
    legacy
        .request(
            json!({"type":"fetch_agents_request","subscribe":{}}),
            "fetch_agents_response",
        )
        .await;
    let muted = client.subscribe(false).await;
    let eligible = [client.subscribe(true).await, client.subscribe(true).await];
    client.heartbeat(agent["id"].clone(), false).await;
    client.prompt(&agent).await;
    let notification = json!({
        "title":"Agent finished","body":"Hello world",
        "data":{"serverId":info["serverId"],"workspaceId":agent["workspaceId"],"agentId":agent["id"],"reason":"finished"}
    });
    let mut seen = vec![];
    let mut notified = 0;
    for _ in 0..3 {
        let event = client.event(ATTENTION).await;
        assert_eq!(event["reason"], "finished");
        assert_eq!(event["agentId"], agent["id"]);
        assert_eq!(event["notification"], notification);
        let id = &event["subscriptionId"];
        assert!(*id == muted || eligible.contains(id));
        assert!(!seen.contains(id));
        seen.push(id.clone());
        if event["shouldNotify"].as_bool().unwrap() {
            assert!(eligible.contains(id));
            notified += 1;
        }
    }
    assert_eq!(notified, 1);
    let observed = observer.event(ATTENTION).await;
    assert_eq!(observed["subscriptionId"], observer_id);
    assert_eq!(observed["notification"], notification);
    assert_eq!(observed["shouldNotify"], false);
    loop {
        let stream = legacy.event("agent_stream").await;
        if stream["event"]["type"] == "attention_required" {
            assert_eq!(stream["agentId"], agent["id"]);
            assert_eq!(stream["event"]["notification"], notification);
            assert_eq!(stream["event"]["shouldNotify"], false);
            assert_eq!(stream["event"]["reason"], "finished");
            for key in ["subscriptionId", "seq", "epoch"] {
                assert!(stream.get(key).is_none(), "{stream}");
            }
            break;
        }
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn focused_visible_suppresses_notification_and_clear_is_per_agent_across_restart() {
    let home = configured_home();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    client.subscribe(true).await;
    let first = client.create(dir.path(), "result-only", None).await;
    let second = client
        .create(dir.path(), "metrics", Some(&first["workspaceId"]))
        .await;
    assert_eq!(first["workspaceId"], second["workspaceId"]);
    client.heartbeat(first["id"].clone(), true).await;
    client.prompt(&first).await;
    let event = client.event(ATTENTION).await;
    assert_eq!(event["agentId"], first["id"]);
    assert_eq!(event["shouldNotify"], false);
    client.prompt(&second).await;
    let event = client.event(ATTENTION).await;
    assert_eq!(event["agentId"], second["id"]);
    assert_eq!(event["shouldNotify"], true);
    client.send_session(json!({"type":"clear_agent_attention","agentId":[second["id"],"missing"],"requestId":"invalid"})).await;
    let snapshots = client.clear(first["id"].clone()).await;
    assert_eq!(snapshots.as_array().unwrap().len(), 1);
    assert_eq!(snapshots[0]["id"], first["id"]);
    assert_eq!(snapshots[0]["requiresAttention"], false);
    assert_eq!(client.unread(&second["id"]).await, true);
    assert!(
        client
            .events
            .iter()
            .all(|e| e["payload"]["requestId"] != "invalid")
    );
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(client.unread(&first["id"]).await, false);
    assert_eq!(client.unread(&second["id"]).await, true);
    let stored = client.clear(json!([first["id"], second["id"]])).await;
    assert_eq!(stored, json!([]));
    assert_eq!(client.unread(&second["id"]).await, false);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn permission_attention_reaches_an_observer_without_notification_opt_in() {
    let home = configured_home();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let subscription = client.subscribe(false).await;
    client.heartbeat(Value::Null, true).await;
    let agent = client.create(dir.path(), "permission-deny", None).await;
    client.prompt(&agent).await;
    let event = client.event(ATTENTION).await;
    assert_eq!(event["agentId"], agent["id"]);
    assert_eq!(event["subscriptionId"], subscription);
    assert_eq!(event["reason"], "permission");
    assert_eq!(event["notification"]["title"], "Agent needs permission");
    assert_ne!(event["notification"]["body"], "Permission requested.");
    assert_eq!(event["shouldNotify"], false);

    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let denied = reader
        .request(
            json!({"type":"clear_agent_attention","agentId":agent["id"]}),
            "rpc_error",
        )
        .await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(client.unread(&agent["id"]).await, true);
    let snapshots = client.clear(agent["id"].clone()).await;
    assert_eq!(snapshots[0]["requiresAttention"], false);
    let permission = &snapshots[0]["pendingPermissions"][0];
    assert_eq!(permission["name"], "Bash");
    client
        .send_session(json!({
            "type":"agent_permission_response","agentId":agent["id"],
            "requestId":permission["id"],"response":{"behavior":"deny","message":"denied by test"}
        }))
        .await;
    let error = client.event(ATTENTION).await;
    assert_eq!(error["reason"], "error");
    assert_eq!(error["notification"]["title"], "Agent needs attention");
    assert_eq!(error["notification"]["body"], "Encountered an error.");
    assert_eq!(error["shouldNotify"], false);
    daemon.shutdown().await.unwrap();
}

pub(crate) struct Recorder(pub(crate) mpsc::UnboundedSender<(Vec<String>, PushNotification)>);

impl PushSender for Recorder {
    fn send(&self, tokens: &[String], notification: &PushNotification) {
        self.0
            .send((tokens.to_vec(), notification.clone()))
            .unwrap();
    }
}

#[tokio::test]
async fn absent_client_push_honors_persisted_preferences_and_revoke() {
    let home = configured_home();
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    client
        .send_session(json!({"type":"register_push_token","token":" muted ","preferences":{}}))
        .await;
    client.send_session(json!({"type":"register_push_token","token":" phone ","preferences":{"events":{"agentFinished":true}}})).await;
    client.heartbeat(Value::Null, false).await;
    daemon.shutdown().await.unwrap();

    let (config, integrations) = offline(home.path());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let daemon = start_daemon_with_push_sender(config, integrations, Arc::new(Recorder(tx)))
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    client.subscribe(true).await;
    let agent = client.create(dir.path(), "metrics", None).await;
    client.prompt(&agent).await;
    let event = client.event(ATTENTION).await;
    assert_eq!(event["shouldNotify"], false);
    let (tokens, notification) = timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokens, ["phone"]);
    assert_eq!(
        json!({"title":notification.title,"body":notification.body,"data":notification.data}),
        event["notification"]
    );

    let mut phone = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    phone
        .send_session(json!({"type":"register_push_token","token":"phone"}))
        .await;
    phone
        .request(
            json!({"type":"push.unregister.request","token":" phone "}),
            "push.unregister.response",
        )
        .await;
    // A heartbeat after revocation must not recreate the source's former lease.
    phone.heartbeat(Value::Null, false).await;
    let file = home.path().join("push-tokens.json");
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let subscriptions = saved["subscriptions"].as_array().unwrap();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0]["token"], "muted");
    daemon.shutdown().await.unwrap();
}
