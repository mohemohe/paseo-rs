#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::path::Path;

use paseo_core::{
    agent_storage::AgentStorage,
    database::open_paseo_database,
    timeline::{TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend},
};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tempfile::TempDir;
use workspace_rpc::{Client, start};

fn configure(home: &Path, command: &Path) {
    std::fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[command]}}}}).to_string(),
    )
    .unwrap();
}

struct Fixture {
    home: TempDir,
    _dir: TempDir,
    daemon: DaemonHandle,
    client: Client,
    id: String,
}

impl Fixture {
    async fn new(title: Option<&str>) -> Option<Self> {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        configure(
            home.path(),
            &fake_claude::find()
                .inspect_err(|error| eprintln!("skipping agent_ops: {error}"))
                .ok()?,
        );
        let daemon = start(home.path()).await;
        let mut client = Client::connect(&daemon, None).await;
        let mut config = json!({"provider":"claude","cwd":dir.path()});
        if let Some(title) = title {
            config["title"] = json!(title);
        }
        let created = client
            .request(
                json!({"type":"agent.create.request","config":config,
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream"}}),
                "agent.create.response",
            )
            .await;
        let id = created["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_owned();
        client
            .request(
                json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
                "agent.timeline.set_subscription.response",
            )
            .await;
        Some(Self {
            home,
            _dir: dir,
            daemon,
            client,
            id,
        })
    }

    async fn fetch(&mut self) -> Value {
        self.client
            .request(
                json!({"type":"fetch_agent_request","agentId":self.id}),
                "fetch_agent_response",
            )
            .await["agent"]
            .clone()
    }

    async fn prompt(&mut self, text: &str) -> Value {
        let ack = self
            .client
            .request(
                json!({"type":"send_agent_message_request","agentId":self.id,"text":text}),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(ack["accepted"], true, "{ack}");
        while self.client.event("agent_stream").await["event"]["type"] != "turn_completed" {}
        self.fetch().await
    }

    async fn archive(&mut self) -> Value {
        let reply = self
            .client
            .request(
                json!({"type":"archive_agent_request","agentId":self.id}),
                "agent_archived",
            )
            .await;
        assert!(reply["archivedAt"].is_string());
        reply["archivedAt"].clone()
    }

    fn storage(&self) -> AgentStorage {
        AgentStorage::new(self.home.path().join("agents"))
    }

    fn timeline_size(&self) -> Option<i64> {
        let db = open_paseo_database(self.home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&db)
            .head(&TimelineScope::root(self.id.clone()))
            .unwrap()
            .map(|head| head.size)
    }

    async fn observer(&self) -> (Client, Value) {
        let mut observer = Client::connect(&self.daemon, None).await;
        let list = observer
            .request(
                json!({"type":"fetch_agents_request","subscribe":{}}),
                "fetch_agents_response",
            )
            .await;
        assert!(list["subscriptionId"].is_string());
        (observer, list["subscriptionId"].clone())
    }
}

#[tokio::test]
async fn delete_removes_registry_timeline_and_directory_entry() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    f.prompt("first").await;
    assert!(f.timeline_size().unwrap() > 0);
    let (mut observer, subscription) = f.observer().await;
    let delete = json!({"type":"delete_agent_request","agentId":f.id});
    let reply = f.client.request(delete.clone(), "agent_deleted").await;
    assert_eq!(reply["agentId"], f.id);
    loop {
        let update = observer.event("agent_update").await;
        if update["kind"] == "remove" {
            assert_eq!(update["subscriptionId"], subscription);
            assert_eq!(update["agentId"], f.id);
            break;
        }
    }
    let list = observer
        .request(
            json!({"type":"fetch_agents_request"}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(list["entries"], json!([]));
    assert!(f.storage().get(&f.id).unwrap().is_none());
    assert_eq!(f.timeline_size(), None);
    let repeated = f.client.request(delete, "agent_deleted").await;
    assert_eq!(repeated["agentId"], f.id);
    f.daemon.shutdown().await.unwrap();
}

async fn patch(client: &mut Client, id: &str, patch: Value) -> Value {
    let reply = client
        .request(
            json!({"type":"agent.metadata.update.request","agentId":id,"patch":patch}),
            "agent.metadata.update.response",
        )
        .await;
    assert_eq!(reply["agentId"], id);
    reply
}

#[tokio::test]
async fn metadata_replaces_top_level_values_and_rejects_reserved_keys_atomically() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let first = json!({"keep":1,"nested":{"remove":1},"delete":true});
    assert_eq!(
        patch(&mut f.client, &f.id, first.clone()).await["metadata"],
        first
    );
    let (mut observer, subscription) = f.observer().await;
    let expected = json!({"keep":1,"nested":{"added":2}});
    let reply = patch(
        &mut f.client,
        &f.id,
        json!({"nested":{"added":2},"delete":null}),
    )
    .await;
    assert_eq!(reply["accepted"], true);
    assert_eq!(reply.get("error"), Some(&Value::Null));
    assert_eq!(reply["metadata"], expected);
    let update = observer.event("agent_update").await;
    assert_eq!(update["subscriptionId"], subscription);
    assert_eq!(update["agent"]["metadata"], expected);
    for key in [
        "mcpServers",
        "pluginAppendSystemPrompt",
        "daemonAppendSystemPrompt",
        "paseoInstructionReceipt",
    ] {
        let reply = patch(&mut f.client, &f.id, json!({(key):null,"keep":false})).await;
        assert_eq!(reply["accepted"], false);
        assert_eq!(reply.get("metadata"), Some(&Value::Null));
        assert!(reply["error"].is_string());
    }
    let missing = patch(&mut f.client, "missing", json!({"x":true})).await;
    assert_eq!(missing["accepted"], false);
    assert_eq!(missing.get("metadata"), Some(&Value::Null));
    assert!(missing["error"].is_string());
    assert_eq!(f.fetch().await["metadata"], expected);
    let stamp = f.archive().await;
    let archived = patch(&mut f.client, &f.id, json!({"keep":null})).await;
    assert_eq!(archived["metadata"], json!({"nested":{"added":2}}));
    let record = f.storage().get(&f.id).unwrap().unwrap();
    assert_eq!(json!(record.archived_at), stamp);
    assert_eq!(json!(record.metadata), archived["metadata"]);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_refresh_and_resume_restore_archived_agent() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let handle = f.prompt("first").await["persistence"].clone();
    assert!(handle["sessionId"].is_string());
    for (request, status) in [
        (
            json!({"type":"refresh_agent_request","agentId":f.id}),
            "agent_refreshed",
        ),
        (
            json!({"type":"resume_agent_request","handle":handle}),
            "agent_resumed",
        ),
    ] {
        f.archive().await;
        let (mut observer, subscription) = f.observer().await;
        let reply = f.client.request(request, "status").await;
        assert_eq!(reply["status"], status);
        assert_eq!(reply["agentId"], f.id);
        let update = observer.event("agent_update").await;
        assert_eq!(update["subscriptionId"], subscription);
        assert_eq!(update["agent"]["id"], f.id);
        assert!(update["agent"]["archivedAt"].is_null());
        assert_eq!(f.fetch().await["capabilities"]["supportsStreaming"], true);
        assert!(
            f.storage()
                .get(&f.id)
                .unwrap()
                .unwrap()
                .archived_at
                .as_option()
                .is_none()
        );
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_refresh_keeps_agent_unarchived_after_failed_reload() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let handle = f.prompt("first").await["persistence"].clone();
    let stamp = f.archive().await;
    let ack = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":f.id,"text":"ignored"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], false);
    f.daemon.shutdown().await.unwrap();
    configure(f.home.path(), &f.home.path().join("missing-claude"));
    f.daemon = start(f.home.path()).await;
    f.client = Client::connect(&f.daemon, None).await;
    let reply = f
        .client
        .request(
            json!({"type":"resume_agent_request","handle":handle}),
            "rpc_error",
        )
        .await;
    assert_eq!(reply["code"], "agent_resume_failed");
    let record = f.storage().get(&f.id).unwrap().unwrap();
    assert_eq!(json!(record.archived_at), stamp);

    let (mut observer, subscription) = f.observer().await;
    let reply = f
        .client
        .request(
            json!({"type":"refresh_agent_request","agentId":f.id}),
            "rpc_error",
        )
        .await;
    assert_eq!(reply["code"], "agent_refresh_failed");
    let update = observer.event("agent_update").await;
    assert_eq!(update["subscriptionId"], subscription);
    assert_eq!(update["agent"]["id"], f.id);
    assert!(update["agent"]["archivedAt"].is_null());
    let record = f.storage().get(&f.id).unwrap().unwrap();
    assert!(record.archived_at.as_option().is_none());
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_message_sets_and_publishes_only_a_missing_title() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let (mut observer, _) = f.observer().await;
    let first = f.prompt("  First   line\nignored").await;
    assert_eq!(first["title"], "First line");
    while observer.event("agent_update").await["agent"]["title"] != "First line" {}
    assert_eq!(f.prompt("second").await["title"], "First line");
    f.daemon.shutdown().await.unwrap();

    let Some(mut named) = Fixture::new(Some("Keep me")).await else {
        return;
    };
    assert_eq!(named.prompt("first").await["title"], "Keep me");
    named.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn peer_message_does_not_consume_the_first_user_title() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let ack = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":f.id,
            "sourceAgentId":"peer","sourceAgentServerId":"remote","text":"peer instructions"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
    while f.client.event("agent_stream").await["event"]["type"] != "turn_completed" {}
    let agent = f.fetch().await;
    assert!(agent["title"].is_null());
    assert!(agent["lastUserMessageAt"].is_null());
    assert_eq!(f.prompt("user title").await["title"], "user title");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn archived_unprompted_agent_can_be_reopened_once_without_persistence() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    f.archive().await;
    let (mut observer, subscription) = f.observer().await;
    let request = json!({"type":"refresh_agent_request","agentId":f.id});
    let reply = f.client.request(request.clone(), "status").await;
    assert_eq!(reply["status"], "agent_refreshed");
    let update = observer.event("agent_update").await;
    assert_eq!(update["subscriptionId"], subscription);
    assert_eq!(update["agent"]["id"], f.id);
    assert!(update["agent"]["archivedAt"].is_null());
    assert!(
        f.storage()
            .get(&f.id)
            .unwrap()
            .unwrap()
            .archived_at
            .as_option()
            .is_none()
    );
    let error = f.client.request(request, "rpc_error").await;
    assert!(error.to_string().contains("lacks persistence"), "{error}");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn hub_execute_alone_cannot_delete_or_read_history() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    for request in [
        json!({"type":"delete_agent_request","agentId":"missing"}),
        json!({"type":"fetch_agent_history_request"}),
    ] {
        let error = client.request(request, "rpc_error").await;
        assert_eq!(error["code"], "access_denied", "{error}");
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn orphan_cleanup_reports_database_failure() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let db = home.path().join(paseo_core::database::DATABASE_FILENAME);
    if db.exists() {
        std::fs::rename(&db, home.path().join("saved.db")).unwrap();
    }
    std::fs::create_dir(&db).unwrap();
    let error = client
        .request(
            json!({"type":"delete_agent_request","agentId":"missing"}),
            "rpc_error",
        )
        .await;
    assert_eq!(error["code"], "handler_error", "{error}");
    daemon.shutdown().await.unwrap();
}
