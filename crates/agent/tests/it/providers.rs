#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_agent::ClaudePromptInput;
use paseo_agent::providers::{
    AcpAgentSession, AcpFlavor, CodexAgentSession, MuseAgentSession, OmpAgentSession,
    PiAgentSession, ProviderKind, ProviderLaunchSpec,
};
use paseo_protocol::{AgentStreamEvent, AgentTimelineItem};
use serde_json::{Value, json};

fn write_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn spec(
    provider_id: &str,
    kind: ProviderKind,
    executable: PathBuf,
    args: &[&str],
    cwd: &Path,
) -> ProviderLaunchSpec {
    ProviderLaunchSpec {
        provider_id: provider_id.to_owned(),
        kind,
        executable,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: BTreeMap::new(),
        cwd: cwd.to_path_buf(),
        model: None,
        mode_id: None,
        thinking_option_id: None,
        provider_options: BTreeMap::new(),
        resume_session_id: None,
        native_handle: None,
        system_prompt: None,
        mcp_servers: BTreeMap::new(),
        disallowed_tools: Vec::new(),
    }
}

fn mcp_servers() -> BTreeMap<String, Value> {
    BTreeMap::from([
        (
            "files".to_owned(),
            json!({"type": "stdio", "command": "mcp-files", "args": ["--ro"], "env": {"ROOT": "/tmp"}}),
        ),
        (
            "remote".to_owned(),
            json!({"type": "http", "url": "https://example.org/mcp", "headers": {"X-Key": "k"}, "alwaysLoad": true}),
        ),
    ])
}

#[tokio::test]
async fn codex_session_initializes_and_streams_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"userAgent": "fake-codex/1.0"}})
    elif method == "model/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"data": [{"id": "gpt-5-codex", "displayName": "GPT-5 Codex", "isDefault": True}], "nextCursor": None}})
    elif method == "thread/start":
        json.dump(msg["params"], open("start.json", "w"))
        send({"jsonrpc": "2.0", "id": mid, "result": {"thread": {"id": "thr-1"}}})
    elif method == "turn/start":
        send({"jsonrpc": "2.0", "id": mid, "result": {"turn": {"id": "turn-1"}}})
        send({"jsonrpc": "2.0", "method": "turn/started", "params": {"threadId": "thr-1", "turn": {"id": "turn-1"}}})
        send({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"itemId": "msg-1", "delta": "hello from codex"}})
        send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"threadId": "thr-1", "turn": {"id": "turn-1", "status": "completed"}}})
"#,
    );
    let mut s = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    s.mcp_servers = mcp_servers();
    let mut session = CodexAgentSession::start(s).await.unwrap();
    assert_eq!(session.session_id().as_deref(), Some("thr-1"));
    let params: Value =
        serde_json::from_slice(&fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    assert_eq!(
        params["config"],
        json!({
            "mcp_servers.files": {"command": "mcp-files", "args": ["--ro"], "env": {"ROOT": "/tmp"}},
            "mcp_servers.remote": {"url": "https://example.org/mcp", "http_headers": {"X-Key": "k"}},
        })
    );
    session
        .send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();

    let mut saw_text = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_text && saw_done) {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_secs(2), session.next_event()).await
        {
            match ev {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item
                        && text.contains("hello from codex")
                    {
                        saw_text = true;
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => saw_done = true,
                _ => {}
            }
        }
    }
    session.close().await.unwrap();
    assert!(saw_text, "expected codex assistant message");
    assert!(saw_done, "expected codex turn completed");
}

#[tokio::test]
async fn codex_turns_name_the_collaboration_mode_with_the_model_of_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    method, result = message.get("method"), {}
    if method == "thread/start":
        result = {"thread": {"id": "thr-1"}, "model": "gpt-default"}
    elif method == "turn/start":
        with open("turns.jsonl", "a") as log:
            log.write(json.dumps(message["params"].get("collaborationMode")) + "\n")
        result = {"turn": {"id": "turn-1"}}
    if "id" in message:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#,
    );
    let s = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    let mut session = CodexAgentSession::start(s).await.unwrap();
    for plan in [None, Some(true), Some(false)] {
        if let Some(plan) = plan {
            session
                .apply_options(&BTreeMap::from([("plan_mode".into(), json!(plan))]))
                .await
                .unwrap();
        }
        session
            .send_prompt(ClaudePromptInput::Text("hi".into()))
            .await
            .unwrap();
    }
    session.close().await.unwrap();
    let turns: Vec<Value> = std::fs::read_to_string(dir.path().join("turns.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let settings = json!({"model":"gpt-default","developer_instructions":null});
    assert_eq!(
        turns,
        [
            Value::Null,
            json!({"mode":"plan","settings":settings}),
            json!({"mode":"default","settings":settings}),
        ]
    );
}

#[tokio::test]
async fn acp_generic_and_copilot_session_streams_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-acp",
        r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        json.dump(msg["params"], open("new.json", "w"))
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": "acp-1",
            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "https://agentclientprotocol.com/protocol/session-modes#allow-all", "name": "Allow All"}]},
            "models": {"currentModelId": "m1", "availableModels": [{"modelId": "m1", "name": "Model 1"}]}
        }})
    elif method == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "acp-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello from acp"}}}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
"#,
    );
    let mut s = spec("copilot", ProviderKind::Copilot, script, &[], dir.path());
    s.mcp_servers = mcp_servers();
    let mut unsupported = s.clone();
    unsupported
        .provider_options
        .insert("supportsMcpServers".into(), json!(false));
    let mut session = AcpAgentSession::start(unsupported, AcpFlavor::Generic)
        .await
        .unwrap();
    session.close().await.unwrap();
    let params: Value =
        serde_json::from_slice(&fs::read(dir.path().join("new.json")).unwrap()).unwrap();
    assert_eq!(params["mcpServers"], json!([]));
    let mut session = AcpAgentSession::start(s, AcpFlavor::Copilot).await.unwrap();
    assert_eq!(session.session_id().as_deref(), Some("acp-1"));
    let params: Value =
        serde_json::from_slice(&fs::read(dir.path().join("new.json")).unwrap()).unwrap();
    assert_eq!(
        params["mcpServers"],
        json!([
            {"name": "files", "command": "mcp-files", "args": ["--ro"], "env": [{"name": "ROOT", "value": "/tmp"}]},
            {"type": "http", "name": "remote", "url": "https://example.org/mcp", "headers": [{"name": "X-Key", "value": "k"}]},
        ])
    );
    session
        .send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();

    let mut saw_text = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_text && saw_done) {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_secs(2), session.next_event()).await
        {
            match ev {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item
                        && text.contains("hello from acp")
                    {
                        saw_text = true;
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => saw_done = true,
                _ => {}
            }
        }
    }
    session.close().await.unwrap();
    assert!(saw_text, "expected acp assistant message");
    assert!(saw_done, "expected acp turn completed");
}

#[tokio::test]
async fn pi_and_omp_sessions_stream_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-pi",
        r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

if "--omp" in sys.argv:
    send({"type": "ready", "protocolVersion": 2})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    mtype = msg.get("type")
    if mtype == "negotiate_protocol":
        send({"id": rid, "type": "response", "command": "negotiate_protocol", "success": True, "data": {"protocolVersion": 2}})
    elif mtype == "get_state":
        send({"id": rid, "type": "response", "command": "get_state", "success": True, "data": {"sessionId": "pi-1", "isStreaming": False}})
    elif mtype == "prompt":
        send({"id": rid, "type": "response", "command": "prompt", "success": True, "data": {}})
        send({"type": "agent_start"})
        send({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "hello from jsonl"}})
        send({"type": "agent_end"})
"#,
    );

    let pi_spec = spec("pi", ProviderKind::Pi, script.clone(), &[], dir.path());
    let mut pi = PiAgentSession::start(pi_spec).await.unwrap();
    pi.send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();
    let mut saw_text = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_text && saw_done) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), pi.next_event()).await {
            match ev {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item
                        && text.contains("hello from jsonl")
                    {
                        saw_text = true;
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => saw_done = true,
                _ => {}
            }
        }
    }
    pi.close().await.unwrap();
    assert!(saw_text && saw_done);

    let omp_spec = spec("omp", ProviderKind::Omp, script, &["--omp"], dir.path());
    let mut omp = OmpAgentSession::start(omp_spec).await.unwrap();
    omp.send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();
    let mut saw_text = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_text && saw_done) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), omp.next_event()).await {
            match ev {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item
                        && text.contains("hello from jsonl")
                    {
                        saw_text = true;
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => saw_done = true,
                _ => {}
            }
        }
    }
    omp.close().await.unwrap();
    assert!(saw_text && saw_done);
}

#[tokio::test]
async fn muse_session_starts_and_streams_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-muse",
        r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1}})
    elif method == "session/start":
        send({"jsonrpc": "2.0", "id": mid, "result": {"session": {"sessionId": "muse-1"}}})
    elif method == "turn/start":
        send({"jsonrpc": "2.0", "id": mid, "result": {"turn": {"id": "mt-1"}}})
        send({"jsonrpc": "2.0", "method": "turn/started", "params": {"sessionId": "muse-1", "turn": {"id": "mt-1"}}})
        send({"jsonrpc": "2.0", "method": "item/updated", "params": {"item": {"itemId": "mi-1", "kind": "agentMessage", "text": ""}}})
        send({"jsonrpc": "2.0", "method": "item/delta", "params": {"itemId": "mi-1", "field": "text", "delta": "hello from muse"}})
        send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"sessionId": "muse-1", "turn": {"id": "mt-1", "status": "completed"}}})
"#,
    );
    let s = spec("muse", ProviderKind::Muse, script, &[], dir.path());
    let mut session = MuseAgentSession::start(s).await.unwrap();
    assert_eq!(session.session_id().as_deref(), Some("muse-1"));
    session
        .send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();

    let mut saw_text = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_text && saw_done) {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_secs(2), session.next_event()).await
        {
            match ev {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item
                        && text.contains("hello from muse")
                    {
                        saw_text = true;
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => saw_done = true,
                _ => {}
            }
        }
    }
    session.close().await.unwrap();
    assert!(saw_text, "expected muse assistant message");
    assert!(saw_done, "expected muse turn completed");
}
