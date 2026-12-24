//! The built-in Muse against a fake `muse serve` that speaks as Muse 1.4 was recorded.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use paseo_agent::providers::{MuseAgentSession, ProviderKind, ProviderLaunchSpec};
use paseo_agent::{ClaudeError, ClaudePromptInput};
use paseo_protocol::{AgentPermissionResponse, AgentStreamEvent};
use serde_json::{Value, json};
use tokio::time::timeout;

const FAKE: &str = r#"#!/usr/bin/env python3
import json, sys

def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)
def notify(method, session="s", **params):
    send(method=method, params={"sessionId": session, **params})
def item(event, id, revision, kind, status="completed", session="s", **more):
    notify("item/" + event, session, item={"itemId": id, "revision": revision, "kind": kind, "status": status, **more})
def end(terminal="completed", **more):
    notify("turn/completed", turnId=turn, terminal=terminal, **more)
def approval(event, stage):
    kinds = ["unresolved" if n >= stage else "approved" for n in (1, 2)]
    notify("approval/" + event, approvalId="a", toolName="shell",
        currentRequirementId={"approvalId": "a", "sourceIndex": stage},
        availableChoices=[
            {"choiceId": "allow_once", "decision": "approved", "label": "Allow once", "scope": "once"},
            {"choiceId": "deny_once", "decision": "denied", "label": "Deny", "scope": "once"}],
        subject={"kind": "shell", "command": "a && b", "workspaceRoot": "/w", "stages": [
            {"position": n, "totalStages": 2, "argv": ["run", str(n)], "requirementId": {"approvalId": "a", "sourceIndex": n},
             "resolution": {"kind": kinds[n - 1]}} for n in (1, 2)]})

log = open("log.jsonl", "a")
log.write(json.dumps(["args", sys.argv[1:]]) + "\n")
turns, turn, stage, busy = 0, None, 1, True
for line in sys.stdin:
    msg = json.loads(line)
    method, params, mid = msg.get("method"), msg.get("params", {}), msg.get("id")
    log.write(json.dumps([method, params]) + "\n")
    log.flush()
    session = {"sessionId": "s", "modelId": "m1", "providerId": "meta", "approvalMode": {"mode": "onRequest"}}
    if method in ("session/start", "session/resume"):
        send(id=mid, result={"session": session, "viewCursor": "v0", "pendingRequests": []})
    elif method == "skill/list":
        send(id=mid, result={"skills": [{"selector": "docs", "description": "Docs", "argumentHint": "<topic>"}]})
    elif method == "session/read":
        send(id=mid, result={"session": {"sessionId": "child", "workspaceRoot": "/w", "title": "Scout"}, "viewCursor": "c0"})
    elif method == "view/page" and params["sessionId"] == "s":
        send(id=mid, result={"nextCursor": None, "events": [{"method": "turn/completed",
            "params": {"sessionId": "s", "turnId": turn, "terminal": "completed", "viewCursor": "v1"}}]})
    elif method == "view/page":
        events = [] if params.get("cursor") else [{"method": "item/completed", "params": {"sessionId": "child", "viewCursor": "c1",
            "item": {"itemId": "ci", "revision": 1, "kind": "agentMessage", "status": "completed", "text": "Found it"}}}]
        send(id=mid, result={"events": events, "nextCursor": None})
    elif method == "session/compact":
        send(id=mid, error={"code": -32000, "message": "no", "data": {"reason": "compaction_unavailable"}})
    elif method == "session/setModel" and busy:
        busy = False
        send(id=mid, error={"code": -32001, "message": "busy", "data": {"kind": "overloaded"}})
    elif method == "turn/start" and params["ifBusy"] == "steer":
        send(id=mid, result={"turnId": turn, "disposition": "steered"})
        item("completed", "late", 1, "agentMessage", text="steered")
        end()
    elif method == "turn/start":
        turns += 1
        turn, prompt = "t%d" % turns, params["displayText"]
        # A turn that Muse runs by itself is not the prompt's.
        notify("turn/started", turnId="own", commandId="other")
        notify("turn/started", turnId=turn, commandId=params["commandId"])
        send(id=mid, result={"turnId": turn, "disposition": "started"})
        if prompt == "reply":
            item("started", "u", 1, "userMessage", text=prompt)
            item("started", "r", 1, "reasoning", "inProgress", summary=[])
            notify("item/delta", itemId="r", field="summary.0", delta="Hmm")
            item("started", "m", 1, "agentMessage", "inProgress", text="")
            notify("item/delta", itemId="m", field="text", delta="hello ")
            notify("item/delta", itemId="m", field="text", delta="from muse")
            item("completed", "m", 2, "agentMessage", text="hello from muse.")
            item("started", "k", 1, "subagent", "inProgress", childSessionId="child", role="scout", objective="Look")
            item("updated", "k", 2, "subagent", "inProgress", childSessionId="child", controlStatus="resultReady", message="Found it")
            notify("session/todoListChanged", items=[{"status": "inProgress", "text": "look"}])
            notify("session/tokenUsage", cumulative={"promptTokens": 5, "outputTokens": 2, "cost": {"usd": 0.5, "partial": False}})
            notify("session/contextUsage", usedTokens=7, windowTokens=100)
            end()
        elif prompt == "gap":
            notify("view/gap", after="v0")
        elif prompt == "approve":
            stage = 1
            send(id=99, method="approval/request", params={"approvalId": "a"})
            approval("requested", 1)
        elif prompt == "ask":
            notify("userInput/requested", userInputId="q", toolName="ask", questions=[
                {"id": "c", "header": "Color", "question": "Which?", "options": [{"label": "Blue"}, {"label": "Red"}], "selection": {"mode": "single"}},
                {"id": "s", "header": "Sizes", "question": "Which?", "options": [{"label": "S"}, {"label": "M"}], "selection": {"mode": "multiple"}}])
        elif prompt == "fail":
            end("failed", error={"kind": "authRequired", "message": "401"})
        elif prompt.startswith("/docs"):
            end()
    elif method == "approval/decide":
        send(id=mid, result={})
        if params["choiceId"] == "allow_once" and params["requirementId"]["sourceIndex"] == 1:
            approval("updated", 2)
        else:
            notify("approval/resolved", approvalId="a")
            end()
    elif method == "userInput/answer":
        send(id=mid, result={})
        notify("userInput/settled", userInputId="q")
        end()
    elif method == "turn/interrupt":
        send(id=mid, result={})
        end("cancelled")
    elif mid is not None and method:
        send(id=mid, result={})
"#;

fn spec(cwd: &Path) -> ProviderLaunchSpec {
    let executable = cwd.join("muse");
    fs::write(&executable, FAKE).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    ProviderLaunchSpec {
        provider_id: "muse".to_owned(),
        label: "Muse Code".to_owned(),
        kind: ProviderKind::Muse,
        executable,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: cwd.to_path_buf(),
        model: None,
        mode_id: None,
        thinking_option_id: Some("high".to_owned()),
        provider_options: BTreeMap::new(),
        resume_session_id: None,
        native_handle: None,
        system_prompt: Some("Be kind".to_owned()),
        mcp_servers: BTreeMap::from([(
            "remote".to_owned(),
            json!({"type": "http", "url": "https://example.org/mcp"}),
        )]),
        disallowed_tools: Vec::new(),
        tool_policy: None,
        launch_wrap: Vec::new(),
        instruction_receipt: None,
        plugin_instructions: false,
        opencode_service: false,
    }
}

/// What the fake CLI was asked, by method.
fn requests(cwd: &Path, method: &str) -> Vec<Value> {
    fs::read_to_string(cwd.join("log.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry[0] == method)
        .map(|mut entry| entry[1].take())
        .collect()
}

async fn next(session: &mut MuseAgentSession) -> AgentStreamEvent {
    timeout(Duration::from_secs(5), session.next_event())
        .await
        .expect("an event")
        .unwrap()
}

async fn send(session: &mut MuseAgentSession, prompt: &str) -> String {
    session
        .send_prompt(ClaudePromptInput::Text(prompt.to_owned()))
        .await
        .unwrap()
}

/// The events up to the end of the turn.
async fn turn(session: &mut MuseAgentSession) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = json!(next(session).await);
        let last = matches!(
            event["type"].as_str(),
            Some("turn_completed" | "turn_failed" | "turn_canceled")
        );
        events.push(event);
        if last {
            return events;
        }
    }
}

fn allow(answers: Option<Value>) -> AgentPermissionResponse {
    AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: answers.map(|answers| BTreeMap::from([("answers".to_owned(), answers)])),
        updated_permissions: None,
    }
}

async fn permission(session: &mut MuseAgentSession) -> Value {
    loop {
        if let AgentStreamEvent::PermissionRequested { request, .. } = next(session).await {
            return json!(request);
        }
    }
}

#[tokio::test]
async fn a_turn_shows_replies_children_todos_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = MuseAgentSession::start(spec(dir.path())).await.unwrap();
    assert_eq!(session.session_id().as_deref(), Some("s"));
    let commands: Vec<_> = session
        .list_commands()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(commands, ["compact", "docs"]);

    let id = send(&mut session, "reply").await;
    let events = turn(&mut session).await;
    assert_eq!(events[0]["type"], "turn_started");
    assert_eq!(events[0]["turnId"], json!(id));
    assert_eq!(events.last().unwrap()["turnId"], json!(id));
    let joined = |kind: &str| -> String {
        let items = events.iter().filter(|event| event["type"] == "timeline");
        let items = items.filter(|event| event["item"]["type"] == kind);
        items
            .filter_map(|event| event["item"]["text"].as_str())
            .collect()
    };
    assert_eq!(joined("reasoning"), "Hmm");
    assert_eq!(joined("assistant_message"), "hello from muse.");
    let calls: Vec<_> = events
        .iter()
        .filter(|event| event["item"]["type"] == "tool_call")
        .map(|event| event["item"]["status"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["running", "completed"]);
    let children: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "provider_subagent_upserted")
        .map(|event| (&event["subagent"]["title"], &event["subagent"]["status"]))
        .collect();
    assert_eq!(
        children,
        [
            (&json!("Scout"), &json!("running")),
            (&json!("Scout"), &json!("completed"))
        ]
    );
    let said: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "provider_subagent_timeline")
        .map(|event| &event["item"]["text"])
        .collect();
    assert_eq!(said, ["Found it"]);
    let todo = events.iter().find(|event| event["item"]["type"] == "todo");
    assert_eq!(todo.unwrap()["item"]["items"][0]["status"], "in_progress");
    let usage = events
        .iter()
        .rfind(|event| event["type"] == "usage_updated");
    assert_eq!(
        usage.unwrap()["usage"],
        json!({"inputTokens": 5.0, "outputTokens": 2.0, "totalCostUsd": 0.5,
            "contextWindowMaxTokens": 100.0, "contextWindowUsedTokens": 7.0})
    );

    assert_eq!(
        requests(dir.path(), "args"),
        [json!([
            "serve",
            "--sandbox-network",
            "proxy-only",
            "--disable-sandbox",
            "--trust-workspace"
        ])]
    );
    assert_eq!(
        requests(dir.path(), "session/start")[0]["config"]["mcpServers"]["remote"],
        json!({"transport": "streamableHttp", "url": "https://example.org/mcp", "headers": {}})
    );
    // Only the first prompt takes the instructions along.
    send(&mut session, "/docs rust").await;
    turn(&mut session).await;
    let prompts = requests(dir.path(), "turn/start");
    assert_eq!(prompts[0]["reasoningEffort"], "high");
    assert_eq!(prompts[0]["input"].as_array().unwrap().len(), 2);
    assert_eq!(
        prompts[1]["input"],
        json!([{"type": "skill", "selector": "docs", "arguments": "rust"}])
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn approvals_and_questions_are_answered_by_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = MuseAgentSession::start(spec(dir.path())).await.unwrap();
    send(&mut session, "approve").await;
    for stage in ["1", "2"] {
        let request = permission(&mut session).await;
        assert_eq!(request["title"], format!("Stage {stage} of 2"));
        assert_eq!(request["detail"]["command"], format!("run {stage}"));
        assert_eq!(request["actions"][1]["behavior"], "deny", "{request}");
        session.respond_permission("a", allow(None)).await.unwrap();
    }
    let events = turn(&mut session).await;
    assert_eq!(events.last().unwrap()["type"], "turn_completed");
    assert!(events.iter().all(|e| e["type"] != "permission_resolved"));
    let decided = requests(dir.path(), "approval/decide");
    assert_eq!(decided[1]["choiceId"], "allow_once");
    assert_eq!(decided[1]["requirementId"]["sourceIndex"], 2);

    send(&mut session, "ask").await;
    let request = permission(&mut session).await;
    assert_eq!(request["kind"], "question");
    assert_eq!(request["input"]["questions"][1]["multiSelect"], true);
    let answers = json!({"Color": "Green", "Sizes": "S, M"});
    session
        .respond_permission("q", allow(Some(answers)))
        .await
        .unwrap();
    turn(&mut session).await;
    assert_eq!(
        requests(dir.path(), "userInput/answer")[0]["answers"],
        json!([
            {"questionId": "c", "freeText": "Green"},
            {"questionId": "s", "selectedLabels": ["S", "M"]}
        ])
    );

    // Full access answers by itself.
    session.set_mode("allowAll").await.unwrap();
    assert_eq!(
        requests(dir.path(), "session/setApprovalMode")[0]["mode"],
        "allowAll"
    );
    send(&mut session, "approve").await;
    let events = turn(&mut session).await;
    assert!(events.iter().all(|e| e["type"] != "permission_requested"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn turns_are_steered_interrupted_and_fail_with_advice() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = MuseAgentSession::start(spec(dir.path())).await.unwrap();
    let steer = || ClaudePromptInput::Text("/docs".to_owned());
    let refused = session.steer(steer()).await.unwrap_err();
    assert!(matches!(refused, ClaudeError::CannotSteer { .. }));
    send(&mut session, "wait").await;
    assert!(!session.can_stop_runtime());
    session.steer(steer()).await.unwrap();
    // A command joins the turn as it is written.
    assert_eq!(
        requests(dir.path(), "turn/start")[1]["input"],
        json!([{"type": "text", "text": "/docs"}])
    );
    let events = turn(&mut session).await;
    assert_eq!(events.last().unwrap()["type"], "turn_completed");
    assert!(session.can_stop_runtime());

    // Events that got lost are read again.
    send(&mut session, "gap").await;
    let events = turn(&mut session).await;
    assert_eq!(events.last().unwrap()["type"], "turn_completed");

    send(&mut session, "wait").await;
    session.interrupt().await.unwrap();
    let events = turn(&mut session).await;
    assert_eq!(events.last().unwrap()["type"], "turn_canceled");

    send(&mut session, "fail").await;
    let events = turn(&mut session).await;
    let error = events.last().unwrap()["error"].as_str().unwrap().to_owned();
    assert!(error.contains("muse login"), "{error}");
    let error = session
        .send_prompt(ClaudePromptInput::Text("/compact".to_owned()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("context limit"), "{error}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_resumed_session_gets_its_model_and_mode_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = spec(dir.path());
    spec.resume_session_id = Some("s".to_owned());
    spec.model = Some("m2".to_owned());
    spec.mode_id = Some("promptUnmatched".to_owned());
    let mut session = MuseAgentSession::start(spec).await.unwrap();
    // Muse was busy the first time.
    let models = requests(dir.path(), "session/setModel");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0], models[1]);
    assert_eq!(
        models[1]["model"],
        json!({"modelId": "m2", "providerId": "meta"})
    );
    let modes = requests(dir.path(), "session/setApprovalMode");
    assert_eq!(modes[0]["mode"], "promptUnmatched");
    session.close().await.unwrap();
}
