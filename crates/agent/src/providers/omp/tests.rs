use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::*;
use crate::providers::manifest::ProviderKind;

/// Does what each prompt names. `state.json` is what `get_state` reports.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys

def send(obj):
    print(json.dumps(obj), flush=True)

def jobs(running):
    send({"type": "extension_ui_request", "id": "s", "method": "setStatus", "statusKey": "paseo:background-work",
          "statusText": json.dumps({"v": 1, "jobs": running})})

with open("log.jsonl", "a") as log:
    print(json.dumps({"args": sys.argv[1:]}), file=log)
used = 0
send({"type": "ready"})
for line in sys.stdin:
    msg = json.loads(line)
    kind, data = msg["type"], {}
    if kind == "abort" and os.path.exists("deaf"):
        send({"id": msg["id"], "type": "response", "success": False, "error": "no"})
        continue
    if kind == "extension_ui_response":
        with open("log.jsonl", "a") as log:
            print(json.dumps(msg), file=log)
        if msg["id"] == "ask-1":
            send({"type": "extension_ui_request", "id": "ask-2", "method": "editor", "title": "Type"})
            continue
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
        continue
    if kind == "get_state":
        busy = os.path.exists("busy")
        data = {"sessionId": "s", "sessionFile": "s.jsonl", "isStreaming": busy}
    elif kind == "get_session_stats":
        used += 1
        data = {"tokens": {"input": min(used, 2)}}
    elif kind == "get_available_commands":
        data = {"commands": [{"name": "jobs", "subcommands": [{"name": "kill"}]}]}
    send({"id": msg["id"], "type": "response", "success": True, "data": data})
    if kind != "prompt":
        continue
    if msg["message"].startswith("/jobs kill"):
        send({"type": "command_output", "text": "Cancelled background job j1"})
        jobs([])
        continue
    if msg["message"] == "no key":
        send({"type": "response", "id": msg["id"], "command": "prompt", "success": False, "error": "No API key"})
        continue
    if msg["message"] == "/local":
        send({"type": "extension_ui_request", "id": "n", "method": "notify", "message": "Heads up", "notifyType": "warning"})
        send({"type": "command_output", "text": "\u001b[1mDone\u001b[0m\n"})
        send({"type": "prompt_result", "id": msg["id"], "agentInvoked": False})
        continue
    send({"type": "agent_start"})
    if msg["message"] == "ask":
        send({"type": "extension_ui_request", "id": "ui-1", "method": "select",
              "title": "Allow tool: bash\nCommand: ls", "options": ["Approve", "Deny"]})
    elif msg["message"] == "question":
        send({"type": "tool_execution_start", "toolCallId": "c", "toolName": "ask", "args": {"questions": [
            {"question": "Which?", "options": [{"label": "a"}]}]}})
        send({"type": "extension_ui_request", "id": "ask-1", "method": "select", "title": "Which?",
              "options": ["a", "Other (type your own)"]})
    elif msg["message"] == "widget":
        send({"type": "extension_ui_request", "id": "w", "method": "form", "html": ""})
    elif msg["message"] == "gone":
        send({"type": "extension_ui_request", "id": "g", "method": "confirm", "title": "Sure?"})
        send({"type": "extension_ui_request", "id": "x", "method": "cancel", "targetId": "g"})
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
    elif msg["message"] == "job":
        jobs([{"id": "j1", "type": "bash", "label": "sleep 9", "intent": "Wait"}, {"id": "t", "type": "task", "label": "x"}])
        send({"type": "agent_end", "isTerminal": False})
    elif msg["message"] == "crash":
        sys.exit(3)
    elif msg["message"] == "tools":
        send({"type": "message_end", "message": {"role": "assistant", "stopReason": "toolUse"}})
    elif msg["message"] == "work":
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
"#;

async fn start(dir: &Path, mode: Option<&str>, timing: Timing) -> OmpAgentSession {
    let executable = dir.join("fake-omp");
    fs::write(&executable, FAKE).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    let spec = ProviderLaunchSpec {
        provider_id: "omp".to_owned(),
        label: "OMP".to_owned(),
        kind: ProviderKind::Omp,
        executable,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: dir.to_path_buf(),
        model: None,
        mode_id: mode.map(str::to_owned),
        thinking_option_id: None,
        system_prompt: None,
        provider_options: BTreeMap::from([("smolModel".to_owned(), json!("small"))]),
        mcp_servers: BTreeMap::new(),
        resume_session_id: None,
        native_handle: None,
        disallowed_tools: Vec::new(),
        tool_policy: None,
        launch_wrap: Vec::new(),
        instruction_receipt: None,
        plugin_instructions: false,
        opencode_service: false,
    };
    OmpAgentSession::start_with(spec, timing).await.unwrap()
}

const SLOW: Timing = Timing {
    silence: Duration::from_secs(60),
    stats: Duration::from_secs(60),
    settle: Duration::from_millis(50),
};

const IMPATIENT: Timing = Timing {
    silence: Duration::from_millis(300),
    ..SLOW
};

async fn prompt(session: &mut OmpAgentSession, text: &str) {
    let prompt = ClaudePromptInput::Text(text.to_owned());
    session.send_prompt(prompt).await.unwrap();
}

async fn next(session: &mut OmpAgentSession) -> AgentStreamEvent {
    tokio::time::timeout(Duration::from_secs(10), session.next_event())
        .await
        .unwrap()
        .unwrap()
}

/// Whether the events end, which tells the daemon that the process is gone.
async fn ends(session: &mut OmpAgentSession) -> bool {
    let end = async { while session.next_event().await.is_some() {} };
    tokio::time::timeout(Duration::from_secs(10), end)
        .await
        .is_ok()
}

fn log(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("log.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn the_mode_starts_omp_again_and_an_approval_answers_with_its_label() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    session.set_mode("full").await.unwrap();
    session.set_mode("ask").await.unwrap();
    let args: Vec<_> = log(dir.path())
        .into_iter()
        .map(|mut entry| {
            let args = entry["args"].as_array_mut().unwrap();
            let extension = args.iter().position(|arg| arg == "--extension").unwrap();
            args.drain(extension..extension + 2);
            entry["args"].take()
        })
        .collect();
    let launched =
        |mode: &str| json!(["--mode", "rpc", "--approval-mode", mode, "--smol", "small"]);
    let mut resumed = launched("always-ask");
    let session_args = [json!("--session"), json!("s.jsonl")];
    resumed.as_array_mut().unwrap().extend(session_args);
    assert_eq!(args, [launched("yolo"), resumed]);

    prompt(&mut session, "ask").await;
    let request = loop {
        if let AgentStreamEvent::PermissionRequested { request, .. } = next(&mut session).await {
            break request;
        }
    };
    assert_eq!(request.title.as_deref(), Some("Allow tool: bash"));
    let error = session.set_mode("full").await.unwrap_err().to_string();
    assert!(error.contains("once the current turn ends"), "{error}");
    let allow = AgentPermissionResponse::Allow {
        selected_action_id: Some("approve".to_owned()),
        updated_input: None,
        updated_permissions: None,
    };
    session
        .respond_permission(&request.id, allow)
        .await
        .unwrap();
    assert!(matches!(
        next(&mut session).await,
        AgentStreamEvent::TurnCompleted { .. }
    ));
    let answer = json!({"type": "extension_ui_response", "id": "ui-1", "value": "Approve"});
    assert_eq!(log(dir.path()).last(), Some(&answer));
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_turn_ends_once_omp_is_idle_and_reports_usage_that_changed_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("busy"), "").unwrap();
    let timing = Timing {
        stats: Duration::from_millis(50),
        ..SLOW
    };
    let mut session = start(dir.path(), None, timing).await;
    prompt(&mut session, "work").await;
    let mut inputs = Vec::new();
    while inputs.len() < 2 {
        match next(&mut session).await {
            AgentStreamEvent::UsageUpdated { usage, turn_id, .. } => {
                assert_eq!(turn_id, None);
                inputs.push(usage.input_tokens.unwrap());
            }
            AgentStreamEvent::TurnCompleted { .. } => panic!("OMP is still busy"),
            _ => {}
        }
    }
    assert_eq!(inputs, [1., 2.]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.received_event_count(), 1, "session totals");
    fs::remove_file(dir.path().join("busy")).unwrap();
    while !matches!(
        next(&mut session).await,
        AgentStreamEvent::TurnCompleted { .. }
    ) {}
    session.close().await.unwrap();
}

fn answered(text: &str) -> AgentPermissionResponse {
    AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: Some([("answers".to_owned(), json!({"Response": text}))].into()),
        updated_permissions: None,
    }
}

#[tokio::test]
async fn dialogs_become_questions_until_omp_closes_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    prompt(&mut session, "question").await;
    let request = loop {
        if let AgentStreamEvent::PermissionRequested { request, .. } = next(&mut session).await {
            break request;
        }
    };
    assert_eq!(request.name, "OMP ask");
    let mine = answered("mine");
    session.respond_permission(&request.id, mine).await.unwrap();
    while !matches!(
        next(&mut session).await,
        AgentStreamEvent::TurnCompleted { .. }
    ) {}
    let answers: Vec<_> = log(dir.path())[1..]
        .iter()
        .map(|entry| (entry["id"].clone(), entry["value"].clone()))
        .collect();
    assert_eq!(
        answers,
        [
            (json!("ask-1"), json!("Other (type your own)")),
            (json!("ask-2"), json!("mine")),
        ]
    );

    // Paseo cannot show this one.
    prompt(&mut session, "widget").await;
    while !matches!(
        next(&mut session).await,
        AgentStreamEvent::TurnCompleted { .. }
    ) {}
    assert_eq!(log(dir.path()).last().unwrap()["cancelled"], true);

    prompt(&mut session, "gone").await;
    let mut asked = None;
    loop {
        match next(&mut session).await {
            AgentStreamEvent::PermissionRequested { request, .. } => asked = Some(request.id),
            AgentStreamEvent::PermissionResolved { request_id, .. } => {
                assert_eq!(asked.take(), Some(request_id));
            }
            AgentStreamEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(asked, None);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_command_that_runs_no_agent_shows_its_output_and_ends_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    prompt(&mut session, "/local").await;
    let mut shown = Vec::new();
    loop {
        match next(&mut session).await {
            AgentStreamEvent::Timeline { item, .. } => shown.push(json!(*item)),
            AgentStreamEvent::TurnCompleted { .. } => break,
            event => panic!("{event:?}"),
        }
    }
    assert_eq!(
        shown,
        [
            json!({"type": "notification", "level": "warning", "message": "Heads up"}),
            json!({"type": "assistant_message", "text": "Done"}),
        ]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_prompt_refused_after_its_acknowledgement_fails_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    prompt(&mut session, "no key").await;
    match next(&mut session).await {
        AgentStreamEvent::TurnFailed { error, .. } => assert_eq!(error, "No API key"),
        event => panic!("{event:?}"),
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn background_jobs_are_reported_and_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    prompt(&mut session, "job").await;
    let mut reports = Vec::new();
    let mut stopping = None;
    loop {
        match next(&mut session).await {
            AgentStreamEvent::BackgroundWorkChanged { items, .. } => {
                reports.push(json!(items));
                if stopping.is_none() {
                    assert!(session.stop_task("t").await.is_err());
                    stopping = Some(tokio::spawn(session.stop_task("j1")));
                }
                if reports.len() == 2 {
                    break;
                }
            }
            AgentStreamEvent::Timeline { item, .. } => panic!("{item:?}"),
            _ => {}
        }
    }
    assert_eq!(
        reports,
        [
            json!([{"taskId": "j1", "kind": "shell", "description": "Wait", "command": "sleep 9", "canStop": true}]),
            json!([]),
        ]
    );
    stopping.unwrap().await.unwrap().unwrap();
    session.close().await.unwrap();
}

#[tokio::test]
async fn the_events_end_when_omp_exits_during_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, SLOW).await;
    prompt(&mut session, "crash").await;
    assert!(ends(&mut session).await);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_silent_turn_fails_unless_omp_waits_for_something() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = start(dir.path(), None, IMPATIENT).await;
    for waiting in ["ask", "tools"] {
        prompt(&mut session, waiting).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        while let Some(event) = session.try_next_event() {
            assert!(
                !matches!(event, AgentStreamEvent::TurnFailed { .. }),
                "{waiting}"
            );
        }
        session.interrupt().await.unwrap();
        while !matches!(
            next(&mut session).await,
            AgentStreamEvent::TurnCanceled { .. }
        ) {}
    }
    prompt(&mut session, "silent").await;
    let failed = loop {
        if let AgentStreamEvent::TurnFailed { error, .. } = next(&mut session).await {
            break error;
        }
    };
    assert_eq!(failed, "OMP provider idle deadline exceeded");
    assert!(matches!(
        session.process_state(),
        ClaudeProcessState::Ready { .. }
    ));

    fs::write(dir.path().join("deaf"), "").unwrap();
    prompt(&mut session, "silent").await;
    while !matches!(
        next(&mut session).await,
        AgentStreamEvent::TurnFailed { .. }
    ) {}
    assert!(matches!(
        session.process_state(),
        ClaudeProcessState::Exited { .. }
    ));
    assert!(ends(&mut session).await);
    session.close().await.unwrap();
}
