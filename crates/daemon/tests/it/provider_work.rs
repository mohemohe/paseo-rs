//! Provider work wire contracts on a disposable, offline daemon.

use crate::fake_claude;
use std::{fs, path::Path, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, integrations::OfflineCommitMessageGenerator,
    start_daemon_with_integrations,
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
            plugin_registry: None,
            network_interfaces: std::sync::Arc::new(
                paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
            ),
            tunnels: Vec::new(),
            gh_program: home.join("missing-gh"),
            tea_program: "/nonexistent/paseo-tests/tea".into(),
            glab_program: home.join("missing-glab"),
            ssh_program: home.join("missing-ssh"),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            git_poll_interval: Duration::from_secs(60),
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
    async fn connect(daemon: &DaemonHandle) -> Self {
        let (socket, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
            .await
            .unwrap();
        let mut client = Self {
            socket,
            events: vec![],
            serial: 0,
        };
        let hello = json!({
            "type":"hello","protocolVersion":1,"clientType":"cli","clientId":"provider-work",
            "capabilities":{"owned_subscriptions":true}
        });
        client
            .socket
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.next().await;
        assert_eq!(info["type"], "status");
        assert_eq!(info["payload"]["features"]["agentDetach"], true);
        client
    }

    async fn next(&mut self) -> Value {
        timeout(Duration::from_secs(15), async {
            loop {
                if let Message::Text(text) = self.socket.next().await.unwrap().unwrap() {
                    let mut frame: Value = serde_json::from_str(&text).unwrap();
                    let msg = frame["message"].take();
                    if msg["type"] == "agent_stream" {
                        let kind = msg["payload"]["event"]["type"].as_str().unwrap();
                        assert!(
                            !matches!(
                                kind,
                                "usage_updated" | "mode_changed" | "background_work_changed"
                            ) && !kind.starts_with("provider_subagent_"),
                            "{msg}"
                        );
                    }
                    return msg;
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

    async fn wait(&mut self, predicate: impl Fn(&Value) -> bool) {
        while !self.events.iter().any(&predicate) {
            let msg = self.next().await;
            self.events.push(msg);
        }
    }

    async fn create(&mut self, home: &Path, script: &str, labels: Value) -> String {
        let p = self
            .request(
                json!({
                    "type":"agent.create.request",
                    "config":{"provider":"claude","cwd":home,"model":"claude-sonnet-4-5"},
                    "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script,"CLAUDE_CONFIG_DIR":home.join("claude"),
                           "PASEO_FAKE_CLAUDE_RECORD_DIR":home},
                    "labels":labels
                }),
                "agent.create.response",
            )
            .await;
        p["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{p}"))
            .to_owned()
    }

    async fn snapshot(&mut self, id: &str) -> Value {
        let p = self
            .request(
                json!({"type":"fetch_agent_request","agentId":id}),
                "fetch_agent_response",
            )
            .await;
        assert_eq!(p["agent"]["id"], id, "{p}");
        p["agent"].clone()
    }

    async fn turn(&mut self, home: &Path, script: &str) -> String {
        let id = self.create(home, script, json!({})).await;
        self.request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
        self.request(
            json!({
                "type":"session.events.set_subscription.request",
                "events":["agent.provider_subagents.update","agent.background_work.update"]
            }),
            "session.events.set_subscription.response",
        )
        .await;
        let p = self
            .request(
                json!({"type":"send_agent_message_request","agentId":id,"messageId":"begin","text":"Begin here"}),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(p["accepted"], true, "{p}");
        self.wait(|m| {
            m["type"] == "agent_stream"
                && m["payload"]["agentId"] == id
                && m["payload"]["event"]["type"] == "turn_completed"
        })
        .await;
        id
    }
}

// Read raw frames so a lenient decoder cannot hide a leaked internal event.
use paseo_client::{
    detach_agent_request, fetch_provider_subagent_timeline_request, list_background_work_request,
    list_provider_subagents_request, stop_background_work_request,
};
use paseo_protocol::AgentTimelineDirection;

async fn setup() -> (tempfile::TempDir, DaemonHandle, Client) {
    let home = tempfile::tempdir().unwrap();
    configure_fake(home.path());
    let daemon = start(home.path()).await;
    let client = Client::connect(&daemon).await;
    (home, daemon, client)
}

#[tokio::test]
async fn subagents() {
    let (home, d, mut c) = setup().await;
    let id = c.turn(home.path(), "subagents").await;
    let p = c
        .request(
            json!(list_provider_subagents_request("list", &id)),
            "agent.provider_subagents.list.response",
        )
        .await;
    let child = &p["subagents"][0];
    assert_eq!(child["status"], "completed", "{p}");
    assert_eq!(child["toolCallId"], "toolu_task_1");
    assert_eq!(child["title"], "general-purpose");
    assert_eq!(child["description"], "Inspect files");
    let sid = child["id"].as_str().unwrap();
    let page = c
        .request(
            json!(fetch_provider_subagent_timeline_request(
                "tail",
                &id,
                sid,
                Some(AgentTimelineDirection::Tail),
                None,
                None
            )),
            "agent.provider_subagents.timeline.get.response",
        )
        .await;
    assert_eq!(page.get("error"), Some(&Value::Null), "{page}");
    let text = "Child found README.md";
    assert!(
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item"]["text"] == text && r["seq"].as_u64().unwrap() >= 1),
        "{page}"
    );
    let parent = c
        .request(
            json!({
                "type":"fetch_agent_timeline_request","agentId":id,
                "direction":"tail","limit":100
            }),
            "fetch_agent_timeline_response",
        )
        .await;
    assert!(
        parent["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { entry["item"]["text"] == "Parent finished" }),
        "{parent}"
    );
    assert!(!parent.to_string().contains(text));
    for kind in ["upsert", "timeline"] {
        assert!(
            c.events
                .iter()
                .any(|m| m["type"] == "agent.provider_subagents.update"
                    && m["payload"]["kind"] == kind
                    && if kind == "upsert" {
                        m["payload"]["subagent"]["id"] == sid
                    } else {
                        m["payload"]["subagentId"] == sid && m["payload"]["item"]["text"] == text
                    }),
            "{kind}"
        );
    }
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn rewind_removes_subagent_before_parent_replacement() {
    let (home, d, mut c) = setup().await;
    let id = c.turn(home.path(), "subagents").await;
    let p = c
        .request(
            json!(list_provider_subagents_request("list", &id)),
            "agent.provider_subagents.list.response",
        )
        .await;
    let sid = p["subagents"][0]["id"].as_str().unwrap();

    // The subagents script records stdin but doesn't write a transcript.
    let snapshot = c.snapshot(&id).await;
    let session = snapshot["persistence"]["sessionId"].as_str().unwrap();
    let project = paseo_agent::claude_project_dir(&home.path().join("claude"), home.path());
    fs::create_dir_all(&project).unwrap();
    let input = fs::read_to_string(home.path().join("stdin.jsonl")).unwrap();
    let prompt = input
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["type"] == "user")
        .unwrap();
    fs::write(project.join(format!("{session}.jsonl")), prompt.to_string()).unwrap();

    c.events.clear();
    let reply = c.request(
        json!({"type":"agent.rewind.request","agentId":id,"messageId":"begin","mode":"conversation"}),
        "agent.rewind.response",
    ).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let removed = c
        .events
        .iter()
        .position(|m| {
            m["type"] == "agent.provider_subagents.update"
                && m["payload"]["kind"] == "remove"
                && m["payload"]["parentAgentId"] == id
                && m["payload"]["subagentId"] == sid
        })
        .unwrap();
    let replacement = c
        .events
        .iter()
        .position(|m| m["type"] == "agent.timeline.replacement")
        .unwrap();
    assert!(removed < replacement);
    let list = c
        .request(
            json!(list_provider_subagents_request("after", &id)),
            "agent.provider_subagents.list.response",
        )
        .await;
    assert_eq!(list["subagents"], json!([]));
    let page = c
        .request(
            json!(fetch_provider_subagent_timeline_request(
                "tail", &id, sid, None, None, None
            )),
            "agent.provider_subagents.timeline.get.response",
        )
        .await;
    assert_eq!(page["error"], "Provider subagent not found");
    assert_eq!(page["rows"], json!([]));
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn background_work() {
    let (home, d, mut c) = setup().await;
    let id = c.turn(home.path(), "subagents").await;
    let p = c
        .request(
            json!(list_background_work_request("list", &id)),
            "agent.background_work.list.response",
        )
        .await;
    let item = &p["items"][0];
    assert_eq!(item["kind"], "shell", "{p}");
    assert_eq!(item["canStop"], true);
    let token = item["stopToken"].as_str().unwrap();
    assert!(!token.is_empty());
    assert_eq!(c.snapshot(&id).await["backgroundWork"]["count"], 1);
    for (t, error) in [
        (
            "wrong",
            json!("Background work is no longer available to stop"),
        ),
        (token, Value::Null),
    ] {
        c.events.clear();
        let r = c
            .request(
                json!(stop_background_work_request(
                    "stop",
                    &id,
                    item["id"].as_str().unwrap(),
                    t
                )),
                "agent.background_work.stop.response",
            )
            .await;
        assert_eq!(r.get("error"), Some(&error), "{r}");
    }
    c.wait(|m| {
        m["type"] == "agent.background_work.update"
            && m["payload"]["agentId"] == id
            && m["payload"]["items"] == json!([])
    })
    .await;
    assert_eq!(c.snapshot(&id).await["backgroundWork"]["count"], 0);
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn usage_and_mode() {
    let (home, d, mut c) = setup().await;
    let id = c.turn(home.path(), "context-usage").await;
    let a = c.snapshot(&id).await;
    assert_eq!(a["lastUsage"]["contextWindowMaxTokens"], 1_000_000.0, "{a}");
    assert_eq!(a["currentModeId"], "plan", "{a}");
    c.request(
        json!({"type":"archive_agent_request","agentId":id}),
        "agent_archived",
    )
    .await;
    let stored = c.snapshot(&id).await;
    assert!(stored["archivedAt"].is_string(), "{stored}");
    assert_eq!(stored["lastUsage"], a["lastUsage"]);
    assert_eq!(stored["currentModeId"], "plan");
    for (target, expected) in [
        ("unknown", "Unknown agent 'unknown'".to_owned()),
        (&id, format!("Agent is archived: {id}")),
    ] {
        let list = c
            .request(
                json!(list_background_work_request("list", target)),
                "agent.background_work.list.response",
            )
            .await;
        let stop = c
            .request(
                json!(stop_background_work_request(
                    "stop", target, "item", "token"
                )),
                "agent.background_work.stop.response",
            )
            .await;
        assert_eq!(list["error"], expected);
        assert_eq!(stop["error"], expected);
    }
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn final_result_without_newline() {
    let (home, d, mut c) = setup().await;
    let id = c.turn(home.path(), "non-utf8-final-result").await;
    let a = c.snapshot(&id).await;
    assert_ne!(a["status"].as_str().unwrap(), "error", "{a}");
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn detach() {
    let (home, d, mut c) = setup().await;
    let parent = c.create(home.path(), "stream", json!({})).await;
    let label = "paseo.parent-agent-id";
    let child = c
        .create(home.path(), "stream", json!({(label):parent}))
        .await;
    assert_eq!(c.snapshot(&child).await["labels"][label], parent);
    for id in [child.as_str(), child.as_str(), "unknown"] {
        let p = c
            .request(
                json!(detach_agent_request("detach", id)),
                "agent.detach.response",
            )
            .await;
        assert_eq!(p["accepted"], id == child, "{p}");
        if id == child {
            assert!(c.snapshot(id).await["labels"].get(label).is_none());
        } else {
            assert!(p["error"].is_string());
        }
    }
    d.shutdown().await.unwrap();
}

#[tokio::test]
async fn composer_commands_and_suggestions() {
    let (home, daemon, mut client) = setup().await;
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("sample.rs"), "").unwrap();
    let suggestions=client.request(json!({"type":"directory_suggestions_request","cwd":project.path(),"query":"smpl","includeFiles":true}),"directory_suggestions_response").await;
    assert_eq!(
        suggestions["entries"],
        json!([{"path":"sample.rs","kind":"file"}])
    );
    assert_eq!(suggestions["error"], Value::Null);
    let missing = client
        .request(
            json!({"type":"list_commands_request","agentId":"missing"}),
            "list_commands_response",
        )
        .await;
    assert_eq!(missing["error"], "Agent not found: missing");
    let draft=client.request(json!({"type":"list_commands_request","agentId":"draft","draftConfig":{"provider":"claude","cwd":project.path()}}),"list_commands_response").await;
    assert_eq!(draft["error"], Value::Null, "{draft}");
    assert_eq!(draft["commands"], json!([]));
    let id = client
        .create(home.path(), "slash-commands", json!({}))
        .await;
    let live = client
        .request(
            json!({"type":"list_commands_request","agentId":id}),
            "list_commands_response",
        )
        .await;
    assert_eq!(live["agentId"], id);
    assert_eq!(live["error"], Value::Null);
    assert_eq!(
        live["commands"],
        json!([{"name":"review","description":"Review changes","argumentHint":"[path]","kind":"skill"}])
    );
    daemon.shutdown().await.unwrap();
}
