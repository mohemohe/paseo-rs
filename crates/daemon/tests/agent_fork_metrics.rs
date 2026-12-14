//! Fork and completion wire contracts on a disposable, offline daemon.
#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

use std::{fs, path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_core::{
    agent_storage::{AgentStorage, StoredAgentRecord},
    database::open_paseo_database,
    timeline::{
        TIMELINE_SCHEMA, TimelineEntry, TimelineScope, TimelineSeed, create_sqlite_timeline_backend,
    },
};
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

struct Offline;

impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected usage request")
    }
}

async fn start(home: &Path) -> DaemonHandle {
    start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.into(),
            listen: "0".into(),
        },
        DaemonIntegrations {
            gh_program: home.join("missing-gh"),
            ssh_program: "/nonexistent/paseo-tests/ssh".into(),
            glab_program: "/nonexistent/paseo-tests/glab".into(),
            git_poll_interval: Duration::from_secs(60),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            claude_usage: Arc::new(Offline),
        },
    )
    .await
    .unwrap()
}

fn configure_fake(home: &Path) {
    let fake = fake_claude::find().expect("required integration test fixture");
    fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
}

struct Client {
    socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    events: Vec<Value>,
    serial: usize,
}

impl Client {
    async fn connect(daemon: &DaemonHandle, permissions: Option<Value>) -> Self {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        let mut client = Self {
            socket,
            events: vec![],
            serial: 0,
        };
        let mut hello = json!({
            "type":"hello","protocolVersion":1,"clientType":"cli","clientId":"fork",
            "capabilities":{"owned_subscriptions":true}
        });
        if let Some(permissions) = permissions {
            hello["sessionPermissions"] = permissions;
        }
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        for key in ["agentForkContext", "agentForkContextCursor"] {
            assert_eq!(info["payload"]["features"][key], true, "{info}");
        }
        client
    }

    async fn next(&mut self) -> Value {
        timeout(Duration::from_secs(15), async {
            loop {
                if let Message::Text(text) = self.socket.next().await.unwrap().unwrap() {
                    let mut frame: Value = serde_json::from_str(&text).unwrap();
                    return frame["message"].take();
                }
            }
        })
        .await
        .expect("session frame")
    }

    async fn request(&mut self, mut message: Value, response: &str) -> Value {
        self.serial += 1;
        let id = self.serial.to_string();
        message["requestId"] = json!(id);
        self.socket
            .send(Message::text(
                json!({"type":"session","message":message}).to_string(),
            ))
            .await
            .unwrap();
        loop {
            let mut next = self.next().await;
            if next["payload"]["requestId"] == id {
                assert_eq!(next["type"], response, "{next}");
                return next["payload"].take();
            }
            self.events.push(next);
        }
    }

    async fn fork(&mut self, agent: &str, mut request: Value) -> Value {
        request["type"] = json!("agent.fork_context.request");
        request["agentId"] = json!(agent);
        self.request(request, "agent.fork_context.response").await
    }

    async fn history(&mut self, id: &str) -> Value {
        let result = self
            .request(
                json!({"type":"fetch_agent_timeline_request","agentId":id,"limit":0}),
                "fetch_agent_timeline_response",
            )
            .await;
        assert_eq!(result["error"], Value::Null, "{result}");
        result
    }

    async fn wait_for_stream(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some(index) = self
                .events
                .iter()
                .position(|msg| msg["type"] == "agent_stream" && matches(&msg["payload"]["event"]))
            {
                return self.events.remove(index)["payload"].take();
            }
            let next = self.next().await;
            self.events.push(next);
        }
    }

    async fn send(&mut self, script: &str, dir: &Path) -> String {
        let created = self.request(json!({
            "type":"agent.create.request", "config":{"provider":"claude","cwd":dir,"model":"claude-sonnet-4-5"},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
        }),"agent.create.response").await;
        let id = created["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"));
        self.request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
        let accepted = self.request(json!({"type":"send_agent_message_request","agentId":id,"messageId":"msg_1","text":"Begin here"}),"send_agent_message_response").await;
        assert_eq!(accepted["accepted"], true, "{accepted}");
        id.to_owned()
    }
}

fn seed(home: &Path, items: Vec<Value>) {
    let mut agent =
        StoredAgentRecord::minimal("source", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    agent.title = paseo_core::storage_json::OptionalNullable::Value("  Source  ".into());
    AgentStorage::new(home.join("agents"))
        .upsert(agent)
        .unwrap();
    let database = open_paseo_database(home, &[TIMELINE_SCHEMA]).unwrap();
    create_sqlite_timeline_backend(&database)
        .create(
            &TimelineScope::root("source"),
            &TimelineSeed {
                entries: items.into_iter().map(TimelineEntry::new).collect(),
                epoch: Some("epoch".into()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn projected_boundaries_and_fork_permissions() {
    let home = tempfile::tempdir().unwrap();
    let task = |status: &str| {
        json!({"type":"tool_call","name":"Task","callId":"job","status":status,"error":null,
        "detail":{"type":"sub_agent","subAgentType":"Explore","description":"Check\n   files","log":"private log"}})
    };
    seed(
        home.path(),
        vec![
            json!({"type":"user_message","text":"  Start  "}),
            json!({"type":"reasoning","text":"hidden"}),
            json!({"type":"tool_call","name":"paseo__create_agent","callId":"ext","status":"completed","error":null,
            "detail":{"type":"unknown","input":{"initialPrompt":"private"},"output":null}}),
            task("running"),
            json!({"type":"assistant_message","text":"First","messageId":"reply"}),
            json!({"type":"assistant_message","text":" answer","messageId":"reply"}),
            task("completed"),
            json!({"type":"user_message","text":"Next"}),
            json!({"type":"reasoning","text":"second turn"}),
            json!({"type":"assistant_message","text":"Last","messageId":"reply"}),
            json!({"type":"user_message","text":"Later"}),
        ],
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let cursor = json!({"epoch":"epoch","seq":6});
    let first = client
        .fork(
            "source",
            json!({"boundaryCursor":cursor,"boundaryMessageId":"reply"}),
        )
        .await;
    assert_eq!(first["error"], Value::Null, "{first}");
    assert_eq!(first["boundaryCursor"], cursor);
    assert_eq!(first["itemCount"], 5);
    assert_eq!(
        first["attachment"],
        json!({
            "type":"text","mimeType":"text/plain","title":"Chat history","contextKind":"chat_history",
            "text":"<chat-history-summary>\nChat history from a previous Paseo agent.\nSource agent: Source\nSource directory: /repo\n\n[User] Start\n[paseo__create_agent]\n[Explore] Check files\n[Assistant] First answer\n</chat-history-summary>"
        })
    );
    let last = client
        .fork("source", json!({"boundaryMessageId":" reply "}))
        .await;
    assert_eq!(last["boundaryMessageId"], "reply");
    assert_eq!(last["boundaryCursor"], Value::Null);
    assert!(
        last["attachment"]["text"]
            .as_str()
            .unwrap()
            .ends_with("[User] Next\n[Assistant] Last\n</chat-history-summary>")
    );
    for cursor in [
        json!({"epoch":"old","seq":6}),
        json!({"epoch":"epoch","seq":5}),
    ] {
        let stale = client
            .fork(
                "source",
                json!({"boundaryCursor":cursor,"boundaryMessageId":"reply"}),
            )
            .await;
        assert_eq!(
            stale["error"],
            "Selected timeline position is no longer available."
        );
        assert_eq!(stale["boundaryCursor"], cursor);
        assert_eq!(stale["itemCount"], 0);
        assert!(stale["attachment"].is_null());
    }
    let missing = client
        .fork("source", json!({"boundaryMessageId":"missing"}))
        .await;
    assert_eq!(
        missing["error"],
        "Selected assistant message is no longer available."
    );
    let mut denied = Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    let error = denied
        .request(
            json!({"type":"agent.fork_context.request","agentId":"source"}),
            "rpc_error",
        )
        .await;
    assert_eq!(error["code"], "access_denied");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_resume_and_refresh_require_workspace_write() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut hub = Client::connect(&daemon, Some(json!(["hub.execute"]))).await;
    let mut writer = Client::connect(&daemon, Some(json!(["workspace.write"]))).await;
    // Invalid inputs distinguish reaching the handler from rejection by the router.
    for (body, code) in [
        (
            json!({"type":"resume_agent_request","handle":null}),
            "agent_resume_failed",
        ),
        (
            json!({"type":"refresh_agent_request","agentId":"missing"}),
            "agent_refresh_failed",
        ),
    ] {
        let denied = hub.request(body.clone(), "rpc_error").await;
        assert_eq!(denied["code"], "access_denied");
        let handled = writer.request(body, "rpc_error").await;
        assert_eq!(handled["code"], code);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_fork_cursor_expires_on_retirement() {
    let home = tempfile::tempdir().unwrap();
    seed(
        home.path(),
        vec![
            json!({"type":"assistant_message","text":"kept","messageId":"kept"}),
            json!({"type":"user_message","text":"retired"}),
        ],
    );
    {
        let database = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        create_sqlite_timeline_backend(&database)
            .retire(&TimelineScope::root("source"), 2, |_, _| Vec::new())
            .unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let stale = client
        .fork(
            "source",
            json!({"boundaryCursor":{"epoch":"epoch","seq":1}}),
        )
        .await;
    assert_eq!(
        stale["error"],
        "Selected timeline position is no longer available."
    );
    let history = client.history("source").await;
    assert_eq!(history["epoch"], "epoch.r1");
    let current = client
        .fork(
            "source",
            json!({"boundaryCursor":{"epoch":history["epoch"],"seq":1}}),
        )
        .await;
    assert_eq!(current["itemCount"], 1, "{current}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_history_and_utf16_truncation_include_the_wrapper() {
    let home = tempfile::tempdir().unwrap();
    let mut items: Vec<_> = (0..215)
        .map(|i| json!({"type":"user_message","text":format!("message {i}")}))
        .collect();
    items.push(json!({"type":"assistant_message","text":format!("head{}tail","日本語".repeat(40_000)), "messageId":"large"}));
    items.push(json!({"type":"user_message","text":"newest"}));
    seed(home.path(), items);
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let large = client
        .fork("source", json!({"boundaryMessageId":"large"}))
        .await;
    assert_eq!(large["itemCount"], 216);
    let text = large["attachment"]["text"].as_str().unwrap();
    assert_eq!(text.encode_utf16().count(), 100_000);
    assert!(text.contains("[Earlier chat history omitted]\n[Assistant] head"));
    assert!(text.contains("\n[Message truncated]\n"));
    assert!(text.ends_with("tail\n</chat-history-summary>"));
    let all = client.fork("source", json!({})).await;
    assert_eq!(all["itemCount"], 217);
    assert!(
        all["attachment"]["text"]
            .as_str()
            .unwrap()
            .ends_with("[Earlier chat history omitted]\n[User] newest\n</chat-history-summary>")
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_flight_fork_copies_the_running_turn() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.send("interrupt", dir.path()).await;
    client
        .wait_for_stream(|event| event["type"] == "turn_started")
        .await;
    let result = client.fork(&id, json!({})).await;
    assert_eq!(result["boundaryCursor"], Value::Null);
    assert_eq!(result["boundaryMessageId"], Value::Null);
    assert!(
        result["attachment"]["text"]
            .as_str()
            .unwrap()
            .contains("[User] Begin here")
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_keeps_the_submitted_prompt_without_a_client_message_id() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":dir.path()},
                "initialPrompt":"Keep this prompt",
                "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"interrupt"}
            }),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap();
    let history = client.history(id).await;
    let item = &history["entries"][0]["item"];
    assert_eq!(item["type"], "user_message");
    assert!(item["messageId"].is_string());
    assert!(item.get("clientMessageId").is_none());
    let fork = client.fork(id, json!({})).await;
    assert!(
        fork["attachment"]["text"]
            .as_str()
            .unwrap()
            .contains("[User] Keep this prompt")
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn metrics_reach_completion_live_footer_and_reopened_history() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.send("metrics", dir.path()).await;
    let done = client
        .wait_for_stream(|event| event["type"] == "turn_completed")
        .await;
    let expected = json!([
        {"label":"Model","value":"claude-sonnet-4-5"},
        {"label":"Elapsed","value":"9.0s"},
        {"label":"Model time","value":"6.0s"},
        {"label":"TTFT","value":"0.8s"},
        {"label":"Steps","value":"3"},
        {"label":"Tokens","value":"1.0K ↑ · 600 ↓"},
        {"label":"Cache","value":"60%","tone":"ok"}
    ]);
    assert_eq!(done["event"]["metrics"], expected);
    let history = client.history(&id).await;
    let entries = history["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|row| row["turnMetrics"].is_array()),
        "{entries:?}"
    );
    let live = client
        .wait_for_stream(|event| event["turnMetrics"].is_array())
        .await;
    assert_eq!(live["event"]["turnMetrics"], expected);
    assert_eq!(live["event"]["turnId"], done["event"]["turnId"]);
    assert_eq!(live["event"]["item"]["type"], "assistant_message");
    assert!(entries.iter().any(|row| row["item"]["type"] == "reasoning"));
    let footer = entries
        .iter()
        .find(|row| row["item"]["type"] == "assistant_message")
        .unwrap();
    assert_eq!(footer["item"]["text"], "Hello world");
    assert_eq!(footer["turnMetrics"], expected);
    assert_eq!(footer["turnId"], done["event"]["turnId"]);
    assert_eq!(footer["seqEnd"], live["seq"]);
    assert_eq!(history["epoch"], live["epoch"]);
    assert_eq!(
        entries
            .iter()
            .filter(|row| row["turnMetrics"].is_array())
            .count(),
        1
    );
    let fork = client.fork(&id, json!({})).await;
    let text = fork["attachment"]["text"].as_str().unwrap();
    assert!(text.contains("[Assistant] Hello world"));
    assert!(!text.contains("short reasoning"));
    daemon.shutdown().await.unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(client.history(&id).await["entries"], history["entries"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn metrics_fall_back_to_the_final_tool_call() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let id = client.send("stream-tool", dir.path()).await;
    let done = client
        .wait_for_stream(|event| event["type"] == "turn_completed")
        .await;
    let history = client.history(&id).await;
    let last = history["entries"].as_array().unwrap().last().unwrap();
    assert_eq!(last["item"]["type"], "tool_call", "{history}");
    assert!(done["event"]["metrics"].is_array());
    assert_eq!(last["turnMetrics"], done["event"]["metrics"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_creates_one_agent_and_sends_history_before_the_prompt() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let log = home.path().join("record");
    seed(
        home.path(),
        vec![json!({"type":"assistant_message","text":"previous answer"})],
    );
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let fork = client.fork("source", json!({})).await;
    let attachment = &fork["attachment"];
    let id = "01234567-89ab-4cde-8fab-0123456789ab";
    let request = json!({
        "type":"workspace.create.request","idempotencyKey":"fork-1",
        "source":{"kind":"directory","path":dir.path()},
        "agent":{
            "agentId":id,"config":{"provider":"claude","cwd":dir.path(),"model":"claude-sonnet-4-5"},
            "initialPrompt":"Continue","attachments":[attachment],"clientMessageId":"msg_fork",
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"metrics","PASEO_FAKE_CLAUDE_RECORD_DIR":log}
        },
        "firstAgentContext":{"prompt":"Client naming hint","attachments":[attachment]}
    });
    let mut restricted = Client::connect(&daemon, Some(json!(["workspace.manage"]))).await;
    let denied = restricted
        .request(request.clone(), "workspace.create.response")
        .await;
    assert_eq!(
        denied["error"],
        "Session is not authorized to create an agent"
    );
    let created = client
        .request(request.clone(), "workspace.create.response")
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    assert_eq!(created["agent"]["id"], id, "{created}");
    assert_eq!(created["agent"]["model"], "claude-sonnet-4-5");
    assert_eq!(created["workspace"]["id"], created["agent"]["workspaceId"]);
    assert_eq!(created["workspace"]["title"], "Continue");
    assert_eq!(created["creation"]["phase"], "completed");
    assert_eq!(created["creation"]["revision"], 4);
    assert_eq!(created["creation"]["agent"], created["agent"]);
    assert_eq!(
        created["creation"]["workspaceId"],
        created["workspace"]["id"]
    );
    let replay = client.request(request, "workspace.create.response").await;
    assert_eq!(replay["creation"], created["creation"]);
    let wait = client
        .request(
            json!({"type":"wait_for_finish_request","agentId":id,"timeoutMs":10000}),
            "wait_for_finish_response",
        )
        .await;
    assert_eq!(wait["status"], "idle", "{wait}");
    let recorded = fs::read_to_string(log.join("stdin.jsonl")).unwrap();
    let users: Vec<Value> = recorded
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["type"] == "user")
        .collect();
    assert_eq!(users.len(), 1);
    assert_eq!(
        users[0]["message"]["content"],
        json!([
            {"type":"text","text":attachment["text"]},
            {"type":"text","text":"Continue"}
        ])
    );
    let history = client.history(id).await;
    assert_eq!(history["entries"][0]["item"]["text"], "Continue");
    assert!(history["entries"][1]["turnMetrics"].is_array(), "{history}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_naming_context_alone_and_outside_agent_directory() {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let dir = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let named = client
        .request(
            json!({
                "type":"workspace.create.request","source":{"kind":"directory","path":dir.path()},
                "firstAgentContext":{"prompt":" A   title\nmore"}
            }),
            "workspace.create.response",
        )
        .await;
    assert_eq!(named["workspace"]["title"], "A title", "{named}");
    assert!(named["agent"].is_null());
    let failure = client
        .request(
            json!({
                "type":"workspace.create.request","source":{"kind":"directory","path":dir.path()},
                "agent":{"config":{"provider":"claude","cwd":home.path()}}
            }),
            "workspace.create.response",
        )
        .await;
    assert_eq!(
        failure["error"], "Agent directory must be inside the workspace source",
        "{failure}"
    );
    assert_eq!(failure["creation"]["failedStage"], "agent");
    assert!(failure["workspace"].is_object());
    assert!(failure["agent"].is_null());
    daemon.shutdown().await.unwrap();
}
