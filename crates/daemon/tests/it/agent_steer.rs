//! Messages sent into a running turn, and what happens to those that cannot join it.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};
use tokio::time::{Duration, Instant, sleep};

use crate::workspace_rpc::{Client, start};

/// Works until it is stopped, except on what another agent says and when it compacts.
const CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys

if "--version" in sys.argv:
    print("codex-cli 0.156.0")
    sys.exit()

def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

turns = 0
for line in sys.stdin:
    request = json.loads(line)
    method, params = request.get("method"), request.get("params", {})
    if method is None:
        with open(os.environ["CODEX_LOG"], "a") as log:
            log.write(json.dumps(["answer", request["result"]["decision"]]) + "\n")
        continue
    text = "".join(part.get("text", "") for part in params.get("input", []))
    if method in ("turn/start", "turn/steer", "thread/goal/set", "thread/compact/start"):
        with open(os.environ["CODEX_LOG"], "a") as log:
            log.write(json.dumps([method, text or params.get("objective") or params.get("status") or ""]) + "\n")
    result, error, id = {}, None, "turn-%d" % turns
    if method == "thread/start":
        result = {"thread": {"id": "thread"}}
    elif method == "skills/list":
        result = {"data": [{"skills": [{"name": "docs", "path": "/s/docs"}]}]}
    elif method in ("turn/start", "thread/compact/start"):
        turns += 1
        id = "turn-%d" % turns
        result = {"turn": {"id": id}} if method == "turn/start" else {}
    elif method == "turn/steer" and "alone" in text:
        error = {"code": -32600, "message": "turn", "data": {"codexErrorInfo": {"activeTurnNotSteerable": {}}}}
    if "id" in request:
        send(id=request["id"], **({"error": error} if error else {"result": result}))
    if method in ("turn/start", "thread/compact/start"):
        send(method="turn/started", params={"threadId": "thread", "turn": {"id": id}})
    if method == "turn/steer" and text == "ask":
        send(id="r", method="item/commandExecution/requestApproval", params={"threadId": "thread", "command": "ls"})
    if method == "turn/interrupt":
        send(method="turn/completed", params={"threadId": "thread", "turn": {"id": id, "status": "interrupted"}})
    if method == "thread/compact/start" or method == "turn/start" and "peer" in text:
        send(method="turn/completed", params={"threadId": "thread", "turn": {"id": id, "status": "completed"}})
"#;

/// The next event of a turn, as its kind and its turn.
async fn turn_event(client: &mut Client) -> (String, String) {
    loop {
        let event = client.event("agent_stream").await;
        let kind = event["event"]["type"].as_str().unwrap_or_default();
        if kind.starts_with("turn_") {
            let turn = event["event"]["turnId"].as_str().unwrap_or_default();
            return (kind.to_owned(), turn.to_owned());
        }
    }
}

#[tokio::test]
async fn a_message_that_cannot_join_the_turn_replaces_it() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let codex = home.path().join("fake-codex");
    let log = home.path().join("codex.jsonl");
    fs::write(&codex, CODEX).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"version": 1, "agents": {"providers": {
            "codex": {"command": [codex], "env": {"CODEX_LOG": log, "CODEX_HOME": home.path()}},
        }}})
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let capabilities = Some(json!({"agent_active_turn_behaviors": true}));
    let (mut client, _) = Client::connect_with_capabilities(&daemon, None, capabilities).await;
    let mut draft = json!({"type": "list_commands_request", "agentId": "draft",
        "draftConfig": {"provider": "codex", "cwd": cwd.path()}});
    let none = client
        .request(draft.clone(), "list_commands_response")
        .await;
    assert_eq!(none["commands"], json!([]), "{none}");
    draft["draftConfig"]["model"] = json!("gpt-x");
    let listed = client.request(draft, "list_commands_response").await;
    let names: Vec<&Value> = listed["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .map(|command| &command["name"])
        .collect();
    assert_eq!(names, ["compact", "docs", "goal"]);
    let created = client
        .request(
            json!({"type": "agent.create.request",
                "config": {"provider": "codex", "cwd": cwd.path(), "title": "Steered",
                    // Older clients name the options so.
                    "featureValues": {"plan_mode": true, "fast_mode": false}}}),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].clone();
    assert!(id.is_string(), "{created}");
    let controls = &created["agent"]["controls"];
    assert_eq!(controls[0]["key"], "service_tier", "{created}");
    assert_eq!(controls[1]["key"], "plan_mode");
    assert_eq!(
        created["agent"]["options"],
        json!({"plan_mode": true, "service_tier": "default"})
    );
    client
        .request(
            json!({"type": "agent.timeline.set_subscription.request", "agentIds": [id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    let send = async |client: &mut Client, text: &str, behavior: &str| {
        let sent = client
            .request(
                json!({"type": "send_agent_message_request", "agentId": id, "text": text,
                    "activeTurnBehavior": behavior}),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(sent["accepted"], true, "{sent}");
    };
    // A prompt written while the agent is open counts at once.
    fs::create_dir(home.path().join("prompts")).unwrap();
    fs::write(home.path().join("prompts/fix.md"), "Fix it").unwrap();
    let listed = client
        .request(
            json!({"type": "list_commands_request", "agentId": id}),
            "list_commands_response",
        )
        .await;
    let commands = listed["commands"].as_array().unwrap();
    let found = commands
        .iter()
        .any(|command| command["name"] == "prompts:fix");
    assert!(found, "{listed}");
    let event = |kind: &str, turn: &str| (kind.to_owned(), turn.to_owned());

    send(&mut client, "work", "steer").await;
    assert_eq!(
        turn_event(&mut client).await,
        event("turn_started", "turn-1")
    );
    send(&mut client, "and this", "steer").await;
    // A goal leaves the turn alone, even when the message would stop it.
    send(&mut client, "/goal ship", "interrupt").await;
    send(&mut client, "/goal pause", "queue").await;
    send(&mut client, "alone", "steer").await;
    assert_eq!(
        turn_event(&mut client).await,
        event("turn_canceled", "turn-1")
    );
    assert_eq!(
        turn_event(&mut client).await,
        event("turn_started", "turn-2")
    );

    // A message answers what Codex waits for.
    let pending = async |client: &mut Client, count: usize| {
        let request = json!({"type": "fetch_agent_request", "agentId": id});
        for _ in 0..200 {
            let agent = client
                .request(request.clone(), "fetch_agent_response")
                .await;
            if agent["agent"]["pendingPermissions"]
                .as_array()
                .unwrap()
                .len()
                == count
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("never had {count} pending approvals");
    };
    send(&mut client, "ask", "steer").await;
    pending(&mut client, 1).await;
    // A goal is no answer.
    send(&mut client, "/goal resume", "steer").await;
    pending(&mut client, 1).await;
    send(&mut client, "another way", "steer").await;
    pending(&mut client, 0).await;

    // So does one that replaces the turn.
    send(&mut client, "ask", "steer").await;
    pending(&mut client, 1).await;
    send(&mut client, "/docs please", "steer").await;
    pending(&mut client, 0).await;
    for (kind, turn) in [("turn_canceled", "turn-2"), ("turn_started", "turn-3")] {
        assert_eq!(turn_event(&mut client).await, event(kind, turn));
    }

    // Another agent does not stop the turn. Its message waits for the end, but its goal does not.
    for (text, behavior) in [("/goal pause", "queue"), ("peer, alone", "steer")] {
        let sent = client
            .request(
                json!({"type": "send_agent_message_request", "agentId": id,
                    "sourceAgentId": "other", "text": text, "activeTurnBehavior": behavior}),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(sent["accepted"], true, "{sent}");
    }
    // Messages of agents gather for a moment first.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fs::read_to_string(&log).unwrap().contains("peer") {
        assert!(Instant::now() < deadline, "the message never went out");
        sleep(Duration::from_millis(20)).await;
    }
    send(&mut client, "goes in", "steer").await;

    // The user can send on what waits, and then it does stop the turn. A command goes alone.
    let sent = client
        .request(
            json!({"type": "send_agent_message_request", "agentId": id, "sourceAgentId": "other",
                "text": "/compact", "activeTurnBehavior": "queue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let sent = client
        .request(
            json!({"type": "send_agent_message_request", "agentId": id, "text": "after it",
                "messageId": "last", "activeTurnBehavior": "queue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let promoted = client
        .request(
            json!({"type": "agent.queue.promote.request", "agentId": id, "messageId": "last",
                "activeTurnBehavior": "steer"}),
            "agent.queue.promote.response",
        )
        .await;
    assert_eq!(promoted["error"], Value::Null, "{promoted}");
    for (kind, turn) in [
        ("turn_canceled", "turn-3"),
        ("turn_started", "turn-4"),
        ("turn_completed", "turn-4"),
        ("turn_started", "turn-5"),
        ("turn_completed", "turn-5"),
        ("turn_started", "turn-6"),
    ] {
        assert_eq!(turn_event(&mut client).await, event(kind, turn));
    }
    // What still waits when the agent is archived does not bring it back.
    send(&mut client, "too late", "queue").await;
    client
        .request(
            json!({"type": "archive_agent_request", "agentId": id}),
            "agent_archived",
        )
        .await;
    send(&mut client, "back", "steer").await;

    let requests: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let (peer, rest): (Vec<Value>, Vec<Value>) = requests
        .into_iter()
        .partition(|row| row[1].as_str().unwrap().contains("peer"));
    let methods: Vec<&Value> = peer.iter().map(|row| &row[0]).collect();
    assert_eq!(methods, ["turn/steer", "turn/steer", "turn/start"]);
    assert_eq!(
        json!(rest),
        json!([
            ["turn/start", "work"],
            ["turn/steer", "and this"],
            ["thread/goal/set", "ship"],
            ["thread/goal/set", "paused"],
            ["turn/steer", "alone"],
            ["turn/start", "alone"],
            ["turn/steer", "ask"],
            ["thread/goal/set", "active"],
            ["turn/steer", "another way"],
            ["answer", "decline"],
            ["turn/steer", "ask"],
            ["answer", "decline"],
            ["turn/start", "$docs please"],
            ["thread/goal/set", "paused"],
            ["turn/steer", "goes in"],
            ["thread/compact/start", ""],
            ["turn/start", "after it"],
            ["turn/start", "back"],
        ])
    );
    daemon.shutdown().await.unwrap();
}
