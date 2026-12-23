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
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
        continue
    if kind == "get_state":
        busy = os.path.exists("busy")
        data = {"sessionId": "s", "sessionFile": "s.jsonl", "isStreaming": busy}
    elif kind == "get_session_stats":
        used += 1
        data = {"tokens": {"input": min(used, 2)}}
    send({"id": msg["id"], "type": "response", "success": True, "data": data})
    if kind != "prompt":
        continue
    send({"type": "agent_start"})
    if msg["message"] == "ask":
        send({"type": "extension_ui_request", "id": "ui-1", "method": "select",
              "title": "Allow tool: bash\nCommand: ls", "options": ["Approve", "Deny"]})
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
    };
    OmpAgentSession::start_with(spec, timing).await.unwrap()
}

const SLOW: Timing = Timing {
    silence: Duration::from_secs(60),
    stats: Duration::from_secs(60),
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
        .iter()
        .map(|entry| entry["args"].clone())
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
