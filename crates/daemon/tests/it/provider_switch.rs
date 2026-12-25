//! Moving an agent to another provider: between two configured Claude providers, and to Codex
//! and back.
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::fake_claude;
use crate::workspace_rpc::{Client, start};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

#[cfg(unix)]
const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    results = {
        "model/list": {"data": [{"id": "gpt-test", "displayName": "Test", "isDefault": True}],
                       "nextCursor": None},
        "thread/start": {"thread": {"id": "thread"}},
        "turn/start": {"turn": {"id": "turn"}},
    }
    if "id" in request:
        send({"id": request["id"], "result": results.get(method, {})})
    if method in ("thread/start", "turn/start"):
        with open(os.environ["CODEX_LOG"], "a") as log:
            log.write(line)
    if method == "turn/start":
        send({"method": "turn/started", "params": {"turn": {"id": "turn"}}})
        send({"method": "item/completed", "params": {"item": {
            "type": "agentMessage", "id": "a1", "text": "From Codex"}}})
        send({"method": "turn/completed", "params": {"turn": {"id": "turn", "status": "completed"}}})
"#;

struct Fixture {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
    daemon: Option<DaemonHandle>,
    client: Client,
    id: String,
}

fn configure(home: &Path, claude: &Path, script: &str, second: &Path) {
    let codex = home.join("fake-codex");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&codex, FAKE_CODEX).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = json!({"version": 1, "agents": {"providers": {
        "claude": {"command": [claude], "env": {
            "PASEO_FAKE_CLAUDE_SCRIPT": script,
            "PASEO_FAKE_CLAUDE_RECORD_DIR": home.join("first-cli"),
            "CLAUDE_CONFIG_DIR": home.join("claude"),
        }},
        "second": {"extends": "claude", "label": "Second", "command": [second], "env": {
            "PASEO_FAKE_CLAUDE_SCRIPT": "stream",
            "PASEO_FAKE_CLAUDE_REPLY": "From second",
            "PASEO_FAKE_CLAUDE_RECORD_DIR": home.join("second-cli"),
            "CLAUDE_CONFIG_DIR": home.join("claude"),
        }},
        "codex": {"command": [codex], "env": {"CODEX_LOG": home.join("codex.jsonl")}},
    }}});
    fs::write(home.join("config.json"), config.to_string()).unwrap();
}

async fn connect(daemon: &DaemonHandle) -> Client {
    let capabilities = json!({
        "owned_subscriptions": true,
        "timeline_rewind_operations": true,
        "timeline_provider_switches": true,
    });
    let (client, info) = Client::connect_with_capabilities(daemon, None, Some(capabilities)).await;
    assert_eq!(info["features"]["providerSwitching"], true, "{info}");
    client
}

impl Fixture {
    async fn new(script: &str, second: Option<&Path>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let fake = fake_claude::find().unwrap();
        configure(home.path(), &fake, script, second.unwrap_or(&fake));
        let daemon = start(home.path()).await;
        let mut client = connect(&daemon).await;
        let created = client
            .request(
                json!({
                    "type": "agent.create.request", "initialPrompt": "first prompt",
                    "config": {"provider": "claude", "cwd": cwd.path(), "title": "Moving"},
                }),
                "agent.create.response",
            )
            .await;
        let id = created["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_owned();
        client
            .request(
                json!({"type": "agent.timeline.set_subscription.request", "agentIds": [id]}),
                "agent.timeline.set_subscription.response",
            )
            .await;
        Self {
            home,
            cwd,
            daemon: Some(daemon),
            client,
            id,
        }
    }

    async fn switch(&mut self, message: &str, extra: Value) -> Value {
        let mut request = json!({
            "type": "agent.provider.switch.request", "agentId": self.id, "provider": "second",
            "text": message, "messageId": message,
        });
        let extra = extra.as_object().unwrap().clone();
        request.as_object_mut().unwrap().extend(extra);
        self.client
            .request(request, "agent.provider.switch.response")
            .await
    }

    async fn agent(&mut self) -> Value {
        self.client
            .request(
                json!({"type": "fetch_agent_request", "agentId": self.id}),
                "fetch_agent_response",
            )
            .await["agent"]
            .clone()
    }

    async fn agent_when(&mut self, ready: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..200 {
            last = self.agent().await;
            if ready(&last) {
                return last;
            }
            sleep(Duration::from_millis(25)).await;
        }
        panic!("agent never got there: {last}");
    }

    async fn idle_on(&mut self, provider: &str) -> Value {
        self.agent_when(|agent| agent["provider"] == provider && agent["status"] == "idle")
            .await
    }

    async fn items(&mut self) -> Vec<Value> {
        let page = self
            .client
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": self.id, "limit": 0,
                    "projection": "projected"}),
                "fetch_agent_timeline_response",
            )
            .await;
        page["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("{page}"))
            .iter()
            .map(|entry| entry["item"].clone())
            .collect()
    }

    fn types(items: &[Value]) -> Vec<&str> {
        items
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .filter(|kind| *kind != "reasoning")
            .collect()
    }

    /// The agent is briefly idle on the new provider before its first turn there.
    async fn prompted_on_second(&mut self) -> Vec<String> {
        timeout(Duration::from_secs(5), async {
            while self.prompts("second-cli").is_empty() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("a prompt on the new provider");
        self.idle_on("second").await;
        self.prompts("second-cli").remove(0)
    }

    /// The text blocks of each prompt the provider's current process read.
    fn prompts(&self, cli: &str) -> Vec<Vec<String>> {
        fs::read_to_string(self.home.path().join(cli).join("stdin.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["type"] == "user")
            .map(|frame| match &frame["message"]["content"] {
                Value::String(text) => vec![text.clone()],
                content => content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| block["text"].as_str().map(str::to_owned))
                    .collect(),
            })
            .collect()
    }

    fn record(&self) -> Value {
        serde_json::from_slice(&fs::read(self.record_path()).unwrap()).unwrap()
    }

    fn record_path(&self) -> PathBuf {
        let mut pending = vec![self.home.path().join("agents")];
        while let Some(path) = pending.pop() {
            for entry in fs::read_dir(path).unwrap().flatten() {
                if entry.path().is_dir() {
                    pending.push(entry.path());
                } else if entry.file_name().to_str() == Some(&format!("{}.json", self.id)) {
                    return entry.path();
                }
            }
        }
        panic!("no stored agent");
    }

    async fn queue(&mut self) -> Vec<Value> {
        let sync = self
            .client
            .request(
                json!({"type": "agent.queue.sync.request", "args": {"agentId": self.id}}),
                "agent.queue.sync.response",
            )
            .await;
        sync["snapshot"]["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{sync}"))
            .iter()
            .map(|row| row["value"].clone())
            .collect()
    }

    async fn shutdown(mut self) {
        self.daemon.take().unwrap().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_switch_keeps_the_conversation_and_hands_it_to_the_new_provider() {
    let mut f = Fixture::new("stream", None).await;
    f.idle_on("claude").await;
    let old = f.record()["persistence"].clone();
    let reply = f
        .switch(
            "carry on",
            json!({"model": "sonnet", "modeId": "acceptEdits"}),
        )
        .await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["error"], Value::Null);
    assert_eq!(reply["agent"]["provider"], "second", "{reply}");
    assert!(reply.get("deliveryStatus").is_none(), "{reply}");
    let marker = timeout(Duration::from_secs(5), async {
        loop {
            let stream = f.client.event("agent_stream").await;
            if stream["event"]["item"]["type"] == "provider_switch" {
                return stream["event"].clone();
            }
        }
    })
    .await
    .expect("the switch reaches a subscribed client");
    assert_eq!(marker["provider"], "second");
    let agent = f.idle_on("second").await;
    assert_eq!(agent["model"], "sonnet", "{agent}");
    assert_eq!(agent["currentModeId"], "acceptEdits", "{agent}");
    assert_eq!(agent["title"], "Moving");

    let mut items = f.items().await;
    items.retain(|item| item["type"] != "reasoning");
    assert_eq!(
        Fixture::types(&items),
        [
            "user_message",
            "assistant_message",
            "provider_switch",
            "user_message",
            "assistant_message"
        ],
        "{items:?}"
    );
    let switch = &items[2];
    assert_eq!(switch["fromProvider"], "claude", "{switch}");
    assert_eq!(switch["toProvider"], "second");
    assert_eq!(switch["toModel"], "sonnet");
    assert_eq!(switch["fromSessionId"], old["sessionId"]);
    assert_eq!(switch["context"]["includedItems"], 2);
    assert_eq!(switch["context"]["truncated"], false);
    // What the provider was told about the past is not part of the user's message.
    assert_eq!(items[3]["text"], "carry on");

    let prompts = f.prompts("second-cli");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    let [history, text] = prompts[0].as_slice() else {
        panic!("{prompts:?}")
    };
    assert_eq!(text, "carry on");
    assert!(
        history.starts_with("<chat-history-summary>\nChat history from this Paseo conversation before switching from claude to second.\nConversation: Moving\n"),
        "{history}"
    );
    assert!(
        history.contains("\n[User] first prompt\n[Assistant] "),
        "{history}"
    );
    assert_eq!(f.record()["previousSessions"], json!([old]));

    let again = f.switch("again", json!({})).await;
    assert_eq!(again["accepted"], false);
    assert_eq!(
        again["error"],
        format!("Agent {} is already using provider 'second'", f.id)
    );
    let unknown = f.switch("unknown", json!({"provider": "nobody"})).await;
    assert_eq!(unknown["error"], "Unknown provider 'nobody'", "{unknown}");

    // A retry of the accepted switch neither moves the agent nor sends the prompt again.
    let retried = f
        .switch(
            "carry on",
            json!({"model": "sonnet", "modeId": "acceptEdits"}),
        )
        .await;
    assert_eq!(retried["accepted"], true, "{retried}");
    let sent = f
        .client
        .request(
            json!({"type": "send_agent_message_request", "agentId": f.id, "text": "next"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    f.idle_on("second").await;
    assert_eq!(f.prompts("second-cli")[1..], [vec!["next".to_owned()]]);

    // A stopped agent has Claude's controls and modes even when its record names none.
    let live = f.agent().await;
    f.daemon.take().unwrap().shutdown().await.unwrap();
    let mut record = f.record();
    let fields = record.as_object_mut().unwrap();
    fields.remove("controls");
    fields.remove("lastAvailableModes");
    fields["config"]["model"] = json!("claude-opus-5-5");
    fs::write(f.record_path(), record.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    f.client = connect(&daemon).await;
    f.daemon = Some(daemon);
    let stopped = f.agent().await;
    assert_eq!(stopped["features"][0]["id"], "fast_mode", "{stopped}");
    assert_eq!(stopped["availableModes"], live["availableModes"]);
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_conversation_goes_to_codex_and_back() {
    let mut f = Fixture::new("stream", None).await;
    f.idle_on("claude").await;
    let extra = json!({"provider": "codex", "providerOptions": {"sandbox_mode": "none"}});
    let reply = f.switch("refused", extra).await;
    assert_eq!(reply["accepted"], false, "{reply}");
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(error.contains("providerOptions.sandbox_mode"), "{reply}");
    f.idle_on("claude").await;
    let extra = json!({"provider": "codex", "model": "gpt-test", "modeId": "full-access"});
    let reply = f.switch("over to you", extra).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["agent"]["provider"], "codex", "{reply}");
    let log = f.home.path().join("codex.jsonl");
    let requests = timeout(Duration::from_secs(5), async {
        loop {
            let log = fs::read_to_string(&log).unwrap_or_default();
            let requests: Vec<Value> = log
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            if requests.iter().any(|r| r["method"] == "turn/start") {
                return requests;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a turn on Codex");
    assert_eq!(requests[0]["method"], "thread/start");
    assert_eq!(requests[0]["params"]["model"], "gpt-test", "{requests:?}");
    assert_eq!(requests.len(), 2, "{requests:?}");
    let input = requests[1]["params"]["input"].to_string();
    assert!(input.contains("[User] first prompt"), "{input}");
    assert!(input.contains("over to you"), "{input}");
    let agent = f.idle_on("codex").await;
    assert_eq!(agent["model"], "gpt-test", "{agent}");
    assert_eq!(agent["currentModeId"], "full-access", "{agent}");

    let reply = f.switch("and back", json!({})).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    let prompt = f.prompted_on_second().await;
    let [history, text] = prompt.as_slice() else {
        panic!("{prompt:?}")
    };
    assert_eq!(text, "and back");
    assert!(
        history.contains("before switching from codex to second"),
        "{history}"
    );
    assert!(
        history.contains("[User] over to you\n[Assistant] From Codex"),
        "{history}"
    );
    let items = f.items().await;
    let providers: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "provider_switch")
        .map(|item| (item["fromProvider"].clone(), item["toProvider"].clone()))
        .collect();
    assert_eq!(
        providers,
        [
            (json!("claude"), json!("codex")),
            (json!("codex"), json!("second"))
        ]
    );
    f.shutdown().await;
}

#[tokio::test]
async fn a_sleeping_agent_leaves_a_provider_that_no_longer_starts() {
    let mut f = Fixture::new("stream", None).await;
    f.idle_on("claude").await;
    f.daemon.take().unwrap().shutdown().await.unwrap();
    configure(
        f.home.path(),
        &f.cwd.path().join("gone"),
        "stream",
        &fake_claude::find().unwrap(),
    );
    let daemon = start(f.home.path()).await;
    f.client = connect(&daemon).await;
    f.daemon = Some(daemon);
    let reply = f.switch("move", json!({})).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    f.idle_on("second").await;
    let prompts = f.prompts("second-cli");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0][0].contains("[User] first prompt"), "{prompts:?}");
    assert_eq!(prompts[0][1], "move");
    f.shutdown().await;
}

#[tokio::test]
async fn a_provider_that_cannot_start_leaves_the_agent_where_it_was() {
    let missing = tempfile::tempdir().unwrap();
    let mut f = Fixture::new("stream", Some(&missing.path().join("gone"))).await;
    f.idle_on("claude").await;
    let reply = f.switch("move", json!({})).await;
    assert_eq!(reply["accepted"], false, "{reply}");
    assert!(reply["error"].is_string(), "{reply}");
    assert!(reply.get("agent").is_none(), "{reply}");
    let sent = f
        .client
        .request(
            json!({"type": "send_agent_message_request", "agentId": f.id, "text": "still here"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    f.idle_on("claude").await;
    let items = f.items().await;
    assert!(
        !Fixture::types(&items).contains(&"provider_switch"),
        "{items:?}"
    );
    assert_eq!(f.prompts("first-cli").last().unwrap(), &["still here"]);
    f.shutdown().await;
}

#[tokio::test]
async fn a_queued_switch_waits_for_the_running_turn() {
    let mut f = Fixture::new("permission-allow", None).await;
    let waiting = f
        .agent_when(|agent| agent["pendingPermissions"][0]["id"].is_string())
        .await;
    let refused = f.switch("now", json!({})).await;
    assert_eq!(
        refused["error"],
        format!("Cannot switch provider while agent {} is running", f.id),
        "{refused}"
    );
    let queued = f
        .switch("later", json!({"activeTurnBehavior": "queue"}))
        .await;
    assert_eq!(queued["accepted"], true, "{queued}");
    assert_eq!(queued["deliveryStatus"], "queued");
    assert_eq!(queued["messageId"], "later");
    assert_eq!(queued["agent"]["provider"], "claude", "{queued}");
    let rows = f.queue().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["providerSwitch"]["provider"], "second", "{rows:?}");

    f.client
        .send_session(json!({
            "type": "agent_permission_response", "agentId": f.id,
            "requestId": waiting["pendingPermissions"][0]["id"],
            "response": {"behavior": "allow"},
        }))
        .await;
    assert_eq!(f.prompted_on_second().await.last().unwrap(), "later");
    let items = f.items().await;
    let at = items
        .iter()
        .position(|item| item["type"] == "provider_switch");
    assert_eq!(items[at.unwrap() + 1]["text"], "later", "{items:?}");
    timeout(Duration::from_secs(5), async {
        while !f.queue().await.is_empty() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the delivered switch leaves the queue");
    f.shutdown().await;
}

#[tokio::test]
async fn a_direct_switch_follows_what_a_stop_held_for_the_old_provider() {
    let mut f = Fixture::new("interrupt", None).await;
    f.agent_when(|agent| agent["status"] == "running").await;
    let held = f
        .client
        .request(
            json!({"type": "send_agent_message_request", "agentId": f.id, "text": "held",
                "messageId": "held", "activeTurnBehavior": "queue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(held["accepted"], true, "{held}");
    f.client
        .request(
            json!({"type": "cancel_agent_request", "agentId": f.id}),
            "cancel_agent_response",
        )
        .await;
    f.idle_on("claude").await;
    assert_eq!(f.queue().await[0]["held"], true);
    let reply = f.switch("move", json!({})).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["deliveryStatus"], "queued", "{reply}");
    // The old provider gets its message first, and what it did is part of the hand-over.
    let prompt = f.prompted_on_second().await;
    assert_eq!(prompt.last().unwrap(), "move");
    assert!(prompt[0].contains("[User] held"), "{prompt:?}");
    assert_eq!(f.prompts("first-cli").last().unwrap(), &["held"]);
    f.shutdown().await;
}

#[tokio::test]
async fn a_promoted_switch_replaces_the_running_turn() {
    let mut f = Fixture::new("interrupt", None).await;
    f.agent_when(|agent| agent["status"] == "running").await;
    let queued = f
        .switch("later", json!({"activeTurnBehavior": "queue"}))
        .await;
    assert_eq!(queued["accepted"], true, "{queued}");
    let promoted = f
        .client
        .request(
            json!({"type": "agent.queue.promote.request", "agentId": f.id, "messageId": "later",
                "activeTurnBehavior": "interrupt"}),
            "agent.queue.promote.response",
        )
        .await;
    assert_eq!(promoted["error"], Value::Null, "{promoted}");
    assert_eq!(f.prompted_on_second().await.last().unwrap(), "later");
    f.shutdown().await;
}

#[tokio::test]
async fn a_queued_switch_that_fails_stays_in_the_queue() {
    let missing = tempfile::tempdir().unwrap();
    let mut f = Fixture::new("permission-allow", Some(&missing.path().join("gone"))).await;
    let waiting = f
        .agent_when(|agent| agent["pendingPermissions"][0]["id"].is_string())
        .await;
    let queued = f
        .switch("later", json!({"activeTurnBehavior": "queue"}))
        .await;
    assert_eq!(queued["accepted"], true, "{queued}");
    f.client
        .send_session(json!({
            "type": "agent_permission_response", "agentId": f.id,
            "requestId": waiting["pendingPermissions"][0]["id"],
            "response": {"behavior": "allow"},
        }))
        .await;
    f.idle_on("claude").await;
    let rows = timeout(Duration::from_secs(5), async {
        loop {
            let rows = f.queue().await;
            if rows[0]["held"] == true {
                return rows;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the failed switch is held");
    assert_eq!(rows[0]["state"], "queued", "{rows:?}");
    assert_eq!(f.agent().await["provider"], "claude");
    f.shutdown().await;
}
