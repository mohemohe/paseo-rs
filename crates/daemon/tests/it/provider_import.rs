//! Import and resume sessions of a provider other than Claude through the daemon WebSocket.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::workspace_rpc::{Client, start};

const LIST: &str = "fetch_recent_provider_sessions_request";
const THREAD: &str = "019-thread";

/// Keeps threads in memory only, so a resumed thread must be the saved one.
const CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys
root = os.environ["CODEX_FAKE_HOME"]
def send(value):
    print(json.dumps(value), flush=True)
saved = {"id": "019-thread", "cwd": root + "/project", "preview": "Fix the parser", "updatedAt": 1735689600,
    "name": "Parser", "model": "gpt-x"}
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {})
    with open(root + "/requests.jsonl", "a") as log:
        log.write(json.dumps({"method": method, "params": params}) + "\n")
    result, error = {}, None
    if method == "thread/list":
        result = {"data": [saved]}
    elif method == "thread/read" and params["threadId"] == "019-empty":
        result = {"thread": {**saved, "id": "019-empty", "turns": []}}
    elif method == "thread/read":
        result = {"thread": {**saved, "turns": [{"id": "t", "startedAt": 1735689600, "completedAt": 1735689660, "items": [
            {"type": "userMessage", "id": "u1", "content": [{"type": "text", "text": "Fix the parser"}]},
            {"type": "agentMessage", "id": "a1", "text": "Done"}]}]}}
    elif method == "thread/start":
        result = {"thread": {"id": "fresh-%d" % os.getpid()}}
    elif method == "thread/resume":
        if params["threadId"] == saved["id"]:
            result = {"thread": {"id": saved["id"]}, "model": "gpt-x", "reasoningEffort": "low",
                "collaborationMode": {"mode": "plan", "settings": {"model": "gpt-x"}}}
        elif params["threadId"] == "019-empty" and "excludeTurns" in params:
            result = {"thread": {"id": "019-empty"}}
        else:
            error = {"code": -32600, "message": "no rollout found for thread id " + params["threadId"]}
    elif method == "turn/start":
        result = {"turn": {"id": "turn"}}
    if "id" in message:
        send({"jsonrpc": "2.0", "id": message["id"], **({"error": error} if error else {"result": result})})
    if method == "turn/start":
        send({"jsonrpc": "2.0", "method": "turn/started", "params": {"turn": {"id": "turn"}}})
        for delta in ["Hel", "lo"]:
            send({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"itemId": "a2", "delta": delta}})
        send({"jsonrpc": "2.0", "method": "item/completed", "params": {"item": {"type": "agentMessage", "id": "a2", "text": "Hello"}}})
        send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"turn": {"id": "turn", "status": "completed"}}})
"#;

fn setup() -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("project");
    fs::create_dir(&cwd).unwrap();
    let codex = root.join("fake-codex");
    fs::write(&codex, CODEX).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let off = json!({"enabled":false});
    fs::write(
        root.join("config.json"),
        json!({"agents":{"providers":{
            "claude":off,"copilot":off,"opencode":off,"antigravity":off,"muse":off,
            "codex":{"command":[codex],"label":"Offline Codex","env":{"CODEX_FAKE_HOME":root}},
            "pi":{"env":{"HOME":root.join("missing")}},
            "broken":{"extends":"codex","label":"Broken","command":[root.join("missing-codex")]},
            "work":{"extends":"codex","label":"Work","enabled":false},
        }}})
        .to_string(),
    )
    .unwrap();
    (home, cwd)
}

fn requests(home: &Path, method: &str) -> Vec<Value> {
    fs::read_to_string(home.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|request| request["method"] == method)
        .map(|request| request["params"].clone())
        .collect()
}

async fn list(client: &mut Client) -> Value {
    client
        .request(
            json!({"type":LIST}),
            "fetch_recent_provider_sessions_response",
        )
        .await
}

async fn prompt(client: &mut Client, id: &Value) {
    client
        .request(
            json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
            "agent.timeline.set_subscription.response",
        )
        .await;
    let ack = client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"Continue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
    loop {
        let event = client.event("agent_stream").await;
        match event["event"]["type"].as_str() {
            Some("turn_completed") => break,
            Some("turn_failed" | "turn_canceled") => panic!("{event}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn codex_session_imports_with_its_history_and_resumes_after_a_restart() {
    let (home, cwd) = setup();
    let mut daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let page = list(&mut client).await;
    assert_eq!(
        page["entries"],
        json!([{
            "providerId":"codex","providerLabel":"Offline Codex","providerHandleId":THREAD,
            "cwd":cwd,"title":"Parser","firstPromptPreview":"Fix the parser",
            "lastPromptPreview":"Fix the parser","lastActivityAt":"2025-01-01T00:00:00.000Z"
        }])
    );
    // One provider failing leaves the others listed.
    let errors = page["providerErrors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{page}");
    assert_eq!(errors[0]["provider"], "broken");

    let import = json!({"type":"import_agent_request","providerId":"codex",
        "providerHandleId":THREAD,"cwd":cwd});
    let reply = client.request(import.clone(), "status").await;
    assert_eq!(reply["status"], "agent_resumed", "{reply}");
    assert_eq!(reply["timelineSize"], 2);
    let agent = &reply["agent"];
    assert_eq!(agent["provider"], "codex");
    assert_eq!(agent["title"], "Parser");
    assert_eq!(agent["model"], "gpt-x");
    assert_eq!(agent["persistence"]["sessionId"], THREAD);
    let id = &reply["agentId"];
    let timeline = json!({"type":"fetch_agent_timeline_request","agentId":id,"limit":0});
    let page = client
        .request(timeline.clone(), "fetch_agent_timeline_response")
        .await;
    let rows = page["entries"].as_array().unwrap();
    assert_eq!(rows[0]["item"]["messageId"], "u1", "{page}");
    assert_eq!(rows[0]["timestamp"], "2025-01-01T00:00:00.000Z");
    assert_eq!(rows[1]["item"]["text"], "Done");
    // The import itself resumes once, to read the settings.
    assert_eq!(requests(home.path(), "thread/resume").len(), 1);

    let page = list(&mut client).await;
    assert_eq!(page["entries"], json!([]));
    assert_eq!(page["filteredAlreadyImportedCount"], 1);
    let again = client.request(import, "status").await;
    assert_eq!(again["status"], "agent_create_failed", "{again}");

    let before = requests(home.path(), "thread/resume").len();
    for resumes in 1..=2 {
        if resumes == 2 {
            drop(client);
            daemon.shutdown().await.unwrap();
            daemon = start(home.path()).await;
            client = Client::connect(&daemon, None).await;
        }
        prompt(&mut client, id).await;
        if resumes == 1 {
            let page = client
                .request(timeline.clone(), "fetch_agent_timeline_response")
                .await;
            let reply = &page["entries"].as_array().unwrap().last().unwrap()["item"];
            assert_eq!(reply["text"], "Hello", "{page}");
        }
        let resumed = requests(home.path(), "thread/resume");
        assert_eq!(resumed.len(), before + resumes);
        assert_eq!(resumed.last().unwrap()["threadId"], THREAD);
        // Nobody chose a mode, so the thread keeps its own permissions.
        assert!(resumed.last().unwrap().get("sandbox").is_none());
        let turns = requests(home.path(), "turn/start");
        assert_eq!(
            turns[resumes - 1]["collaborationMode"],
            json!({"mode":"plan","settings":{
                "model":"gpt-x","reasoning_effort":"low","developer_instructions":null
            }})
        );
        assert_eq!(turns[resumes - 1]["effort"], "low");
        assert!(turns[resumes - 1].get("sandboxPolicy").is_none());
        assert!(turns[resumes - 1].get("approvalPolicy").is_none());
    }
    assert!(requests(home.path(), "thread/start").is_empty());
    daemon.shutdown().await.unwrap();
}

/// Both providers use the same Codex directory, so they keep the same threads.
#[tokio::test]
async fn a_thread_of_one_codex_provider_is_not_imported_again_by_another() {
    let (home, cwd) = setup();
    let config = home.path().join("config.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["agents"]["providers"]["work"]["enabled"] = json!(true);
    fs::write(&config, settings.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(
        list(&mut client).await["entries"].as_array().unwrap().len(),
        2
    );
    let import = |provider: &str| {
        json!({"type":"import_agent_request","providerId":provider,
            "providerHandleId":THREAD,"cwd":cwd})
    };
    let reply = client.request(import("work"), "status").await;
    assert_eq!(reply["status"], "agent_resumed", "{reply}");
    let page = list(&mut client).await;
    assert_eq!(page["entries"], json!([]));
    assert_eq!(page["filteredAlreadyImportedCount"], 2);
    let again = client.request(import("codex"), "status").await;
    assert_eq!(again["status"], "agent_create_failed", "{again}");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_without_turns_starts_over_when_its_thread_was_never_saved() {
    let (home, cwd) = setup();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({"type":"create_agent_request","config":{"provider":"codex","cwd":cwd}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    daemon.shutdown().await.unwrap();
    drop(client);

    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    prompt(&mut client, &created["agentId"]).await;
    assert_eq!(requests(home.path(), "thread/start").len(), 2);
    let agent = client
        .request(
            json!({"type":"fetch_agent_request","agentId":created["agentId"]}),
            "fetch_agent_response",
        )
        .await;
    let session = &agent["agent"]["persistence"]["sessionId"];
    assert_eq!(
        requests(home.path(), "turn/start")[0]["threadId"],
        *session,
        "{agent}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn imported_session_without_history_is_never_replaced_by_a_new_one() {
    let (home, cwd) = setup();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let import = json!({"type":"import_agent_request","providerId":"codex",
        "providerHandleId":"019-empty","cwd":cwd});
    let reply = client.request(import, "status").await;
    assert_eq!(reply["status"], "agent_resumed", "{reply}");
    assert_eq!(reply["timelineSize"], 0);
    let id = &reply["agentId"];
    let ack = client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"Continue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], false, "{ack}");
    assert!(
        ack["error"].as_str().unwrap().contains("no rollout"),
        "{ack}"
    );
    assert!(requests(home.path(), "thread/start").is_empty());
    let agent = client
        .request(
            json!({"type":"fetch_agent_request","agentId":id}),
            "fetch_agent_response",
        )
        .await;
    assert_eq!(
        agent["agent"]["persistence"]["sessionId"], "019-empty",
        "{agent}"
    );
    daemon.shutdown().await.unwrap();
}
