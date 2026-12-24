#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_agent::providers::{
    AcpAgentSession, AcpFlavor, CodexAgentSession, OmpAgentSession, PiAgentSession, ProviderKind,
    ProviderLaunchSpec, ProviderOverrideInput, ProviderSession, StoredPrompt,
    archive_native_session, resolve_provider_registry,
};
use paseo_agent::{
    ClaudeError, ClaudePromptInput, ClaudeRewindCut, ClaudeRewindOutcome, ProviderImageStore,
};
use paseo_protocol::{AgentRewindMode, AgentStreamEvent, AgentTimelineItem};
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
        label: "Test".to_owned(),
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
        tool_policy: None,
        launch_wrap: Vec::new(),
        instruction_receipt: None,
        plugin_instructions: false,
        opencode_service: false,
    }
}

/// The reply of the running turn, joined the way the timeline joins its chunks.
macro_rules! reply {
    ($session:expr) => {{
        let mut reply = String::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), $session.next_event())
                .await
                .unwrap()
                .unwrap();
            match event {
                AgentStreamEvent::Timeline { item, .. } => {
                    if let AgentTimelineItem::AssistantMessage { text, .. } = *item {
                        reply.push_str(&text);
                    }
                }
                AgentStreamEvent::TurnCompleted { .. } => break reply,
                _ => {}
            }
        }
    }};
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
        shot = {"type": "mcpToolCall", "id": "call-1", "server": "s", "tool": "shot", "status": "completed", "result": {"content": [
            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}]}}
        send({"jsonrpc": "2.0", "method": "item/started", "params": {"item": {**shot, "status": "inProgress", "result": None}}})
        send({"jsonrpc": "2.0", "method": "item/completed", "params": {"item": shot}})
        send({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"itemId": "msg-1", "delta": "hello "}})
        send({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"itemId": "msg-1", "delta": "from codex"}})
        send({"jsonrpc": "2.0", "method": "item/completed", "params": {"item": {"type": "agentMessage", "id": "msg-1", "text": "hello from codex."}}})
        send({"jsonrpc": "2.0", "method": "turn/completed", "params": {"threadId": "thr-1", "turn": {"id": "turn-1", "status": "completed"}}})
"#,
    );
    let mut s = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    s.mcp_servers = mcp_servers();
    let mut session = CodexAgentSession::start(s).await.unwrap();
    session.set_image_store(image_store(dir.path()));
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

    let reply = reply!(session);
    let (image, text) = reply.trim_start().split_once("\n\n").unwrap();
    assert!(
        image.starts_with("![") && image.contains("image.png"),
        "{image}"
    );
    assert_eq!(text, "hello from codex.");
    session.close().await.unwrap();
}

#[tokio::test]
async fn codex_takes_the_schema_of_an_answer() {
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
        result = {"thread": {"id": "thr-1"}}
    elif method == "turn/start":
        with open("turns.jsonl", "a") as log:
            log.write(json.dumps(message["params"].get("outputSchema")) + "\n")
        result = {"turn": {"id": "turn-1"}}
    if "id" in message:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#,
    );
    let s = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    let mut session = ProviderSession::start_non_claude(s).await.unwrap();
    let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}});
    session
        .send_structured_prompt("hi".into(), &schema)
        .await
        .unwrap();
    session.send_prompt("hi".into()).await.unwrap();
    let refused = session
        .send_structured_prompt("hi".into(), &json!({"type": "array"}))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("root object"), "{refused}");
    session.close().await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("turns.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>(),
        [
            json!({"type": "object", "properties": {"ok": {"type": "boolean"}},
                "additionalProperties": false, "required": ["ok"]}),
            Value::Null,
        ]
    );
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
            params = message["params"]
            log.write(json.dumps([params.get("collaborationMode"), params.get("approvalsReviewer")]) + "\n")
        result = {"turn": {"id": "turn-1"}}
    if "id" in message:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#,
    );
    let mut s = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    s.mode_id = Some("auto-review".to_owned());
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
            json!([null, "auto_review"]),
            json!([{"mode":"plan","settings":settings}, "auto_review"]),
            json!([{"mode":"default","settings":settings}, "auto_review"]),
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
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "acp-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello "}}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "acp-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "from acp"}}}})
        text = msg["params"]["prompt"][0]["text"]
        if text in ("edit", "choose"):
            options = [{"optionId": "no", "kind": "reject_once"}, {"optionId": "yes", "kind": "allow_once"}]
            if text == "choose":
                options.append({"optionId": "other", "kind": "allow_once"})
            send({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {
                "sessionId": "acp-1", "toolCall": {"toolCallId": "c", "title": "Edit"}, "options": options}})
            answer = json.loads(sys.stdin.readline())["result"]["outcome"]["optionId"]
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "acp-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": " " + answer}}}})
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

    assert_eq!(reply!(session), "hello from acp");
    session.apply_options(&BTreeMap::from([("auto_accept".to_owned(), json!(true))]));
    let edit = ClaudePromptInput::Text("edit".into());
    session.send_prompt(edit).await.unwrap();
    assert_eq!(reply!(session), "hello from acp yes");
    // What the user chooses from is still asked.
    let choose = ClaudePromptInput::Text("choose".into());
    session.send_prompt(choose).await.unwrap();
    let asked = async {
        loop {
            if let AgentStreamEvent::PermissionRequested { .. } =
                session.next_event().await.unwrap()
            {
                return;
            }
        }
    };
    let asked = tokio::time::timeout(Duration::from_secs(10), asked).await;
    asked.expect("the user chooses");
    session.close().await.unwrap();
}

#[tokio::test]
async fn pi_takes_mcp_servers_through_its_own_mcp_or_the_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    fs::create_dir(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("mcp.json"),
        r#"{"settings":{"toolPrefix":"x"},"mcp-servers":{"mine":{"command":"mine"}}}"#,
    )
    .unwrap();
    let script = write_exec(
        dir.path(),
        "fake-pi",
        r#"#!/usr/bin/env python3
import json, os, sys

files = [arg for arg in sys.argv[1:] if arg.startswith("/")]
path = files[0]
flag = sys.argv[sys.argv.index(path) - 1]
with open("launches.jsonl", "a") as log:
    log.write(json.dumps({"flag": flag, "path": path, "text": open(path).read(),
                          "extra": [open(file).read() for file in files[1:]]}) + "\n")
source = {"builtin": {"path": "builtin:mcp"}, "adapter": {"path": "/x/pi-mcp-adapter/index.ts"}}
kind = os.environ["FAKE_PI_MCP"]
commands = [{"name": "mcp", "source": "extension", "sourceInfo": source[kind]}] if kind in source else []
for line in sys.stdin:
    msg = json.loads(line)
    data = {"get_state": {"sessionId": "pi-1"}, "get_commands": {"commands": commands}}
    print(json.dumps({"id": msg["id"], "type": "response", "command": msg["type"], "success": True,
                      "data": data.get(msg["type"], {})}), flush=True)
"#,
    );
    let start = async |kind: &str, servers: BTreeMap<String, Value>| {
        let _ = fs::remove_file(dir.path().join("launches.jsonl"));
        let mut s = spec("pi", ProviderKind::Pi, script.clone(), &[], dir.path());
        s.env = BTreeMap::from([
            ("FAKE_PI_MCP".to_owned(), kind.to_owned()),
            (
                "PI_CODING_AGENT_DIR".to_owned(),
                agent_dir.to_string_lossy().into_owned(),
            ),
        ]);
        s.mcp_servers = servers;
        s.system_prompt = Some(" Be \"brief\"\n".to_owned());
        let session = PiAgentSession::start(s).await;
        let launches: Vec<Value> = fs::read_to_string(dir.path().join("launches.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (session, launches)
    };
    let remote = json!({"url": "https://example.org/mcp", "headers": {"X-Key": "k"}});
    let files = json!({"command": "mcp-files", "args": ["--ro"], "env": {"ROOT": "/tmp"}});

    let (session, launches) = start("builtin", mcp_servers()).await;
    let mut session = session.unwrap();
    assert!(session.capabilities().supports_mcp_servers);
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["flag"], "--extension");
    let text = launches[0]["text"].as_str().unwrap();
    assert!(text.contains(&json!({"files": files, "remote": remote}).to_string()));
    // The file holds credentials, so it goes away with the session.
    let path = PathBuf::from(launches[0]["path"].as_str().unwrap());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    session.close().await.unwrap();
    drop(session);
    assert!(!path.exists());

    let (session, launches) = start("adapter", mcp_servers()).await;
    let mut session = session.unwrap();
    assert!(session.capabilities().supports_mcp_servers);
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1]["flag"], "--mcp-config");
    let mut adapted = remote.clone();
    adapted["auth"] = json!(false);
    adapted["oauth"] = json!(false);
    assert_eq!(
        serde_json::from_str::<Value>(launches[1]["text"].as_str().unwrap()).unwrap(),
        json!({
            "settings": {"toolPrefix": "x"},
            "mcpServers": {"mine": {"command": "mine"}, "files": files, "remote": adapted},
        })
    );
    session.close().await.unwrap();

    // The next session of the same setup gives the adapter its file right away.
    let (session, launches) = start("adapter", mcp_servers()).await;
    session.unwrap().close().await.unwrap();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["flag"], "--mcp-config");
    let extension = launches[0]["extra"][0].as_str().unwrap();
    assert!(
        extension.contains(r#"const append = "Be \"brief\"";"#),
        "{extension}"
    );

    let sse = BTreeMap::from([("old".to_owned(), json!({"type": "sse", "url": "https://x"}))]);
    let (session, _) = start("builtin", sse.clone()).await;
    let error = session.err().unwrap();
    assert!(error.contains("SSE server \"old\""), "{error}");
    // A Pi without MCP starts without the servers.
    let (session, _) = start("none", sse).await;
    let mut session = session.unwrap();
    assert!(!session.capabilities().supports_mcp_servers);
    session.close().await.unwrap();
}

#[tokio::test]
async fn opencode_registers_mcp_servers_before_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-opencode",
        r#"#!/usr/bin/env python3
import json, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if "--version" in sys.argv:
    print("1.2.3")
    sys.exit()

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        body = json.loads(raw)
        with open("requests.jsonl", "a") as log:
            log.write(json.dumps({"path": self.path.split("?")[0], "body": body}) + "\n")
        result = {"id": "ses_1"}
        if self.path.startswith("/mcp"):
            failed = body["name"] in ("broken", "paseo")
            result = {body["name"]: {"status": "failed", "error": "refused"} if failed else {"status": "connected"}}
        reply = json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#,
    );
    let opencode = |servers: BTreeMap<String, Value>| {
        let mut s = spec(
            "opencode",
            ProviderKind::OpenCode,
            script.clone(),
            &[],
            dir.path(),
        );
        s.mcp_servers = servers;
        s
    };
    let paseo = json!({"type": "http", "url": "http://127.0.0.1:1/mcp/agents?callerAgentId=a"});
    let mut servers = mcp_servers();
    // Paseo's own tools are not worth failing the agent for.
    servers.insert("paseo".to_owned(), paseo.clone());
    let mut session = ProviderSession::start_non_claude(opencode(servers))
        .await
        .unwrap();
    session.close().await.unwrap();
    let requests: Vec<Value> = fs::read_to_string(dir.path().join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        requests,
        [
            json!({"path": "/mcp", "body": {"name": "files", "config": {
                "type": "local", "command": ["mcp-files", "--ro"],
                "environment": {"ROOT": "/tmp"}, "enabled": true}}}),
            json!({"path": "/mcp", "body": {"name": "paseo", "config": {
                "type": "remote", "url": paseo["url"], "enabled": true}}}),
            json!({"path": "/mcp", "body": {"name": "remote", "config": {
                "type": "remote", "url": "https://example.org/mcp",
                "headers": {"X-Key": "k"}, "enabled": true}}}),
            json!({"path": "/session", "body": {}}),
        ]
    );

    let broken = BTreeMap::from([(
        "broken".to_owned(),
        json!({"type": "stdio", "command": "x"}),
    )]);
    let error = ProviderSession::start_non_claude(opencode(broken.clone())).await;
    assert_eq!(
        error.err().unwrap(),
        "Failed to add OpenCode MCP server 'broken': refused"
    );
    let mut shared = opencode(broken);
    shared
        .env
        .insert("OPENCODE_SERVER_URL".into(), "http://127.0.0.1:1".into());
    let error = ProviderSession::start_non_claude(shared)
        .await
        .err()
        .unwrap();
    assert!(error.contains("shared server"), "{error}");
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
        send({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "hello "}})
        send({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "from jsonl."}})
        send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
    else:
        send({"id": rid, "type": "response", "command": mtype, "success": True, "data": {}})
"#,
    );

    let pi_spec = spec("pi", ProviderKind::Pi, script.clone(), &[], dir.path());
    let mut pi = PiAgentSession::start(pi_spec).await.unwrap();
    pi.send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();
    assert_eq!(reply!(pi), "hello from jsonl.");
    pi.close().await.unwrap();

    let omp_spec = spec("omp", ProviderKind::Omp, script, &["--omp"], dir.path());
    let mut omp = OmpAgentSession::start(omp_spec).await.unwrap();
    omp.send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();
    assert_eq!(reply!(omp), "hello from jsonl.");
    omp.close().await.unwrap();
}

/// Skills, custom prompts, `/compact`, `/goal` and messages sent into a running turn.
#[tokio::test]
async fn codex_runs_commands_and_takes_prompts_into_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, sys

if "--version" in sys.argv:
    print("codex-cli 0.156.0")
    sys.exit()
assert sys.argv[1:] == ["app-server", "--enable", "goals"], sys.argv

def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)
def turn(kind, id, thread="root", **more):
    send(method="turn/" + kind, params={"threadId": thread, "turn": {"id": id, **more}})

turns = 0
for line in sys.stdin:
    msg = json.loads(line)
    method, params, mid = msg.get("method"), msg.get("params", {}), msg.get("id")
    if method in ("turn/start", "turn/steer", "thread/goal/set"):
        with open("requests.jsonl", "a") as log:
            log.write(json.dumps([method, params.get("input") or params]) + "\n")
    if method == "thread/start":
        send(id=mid, result={"thread": {"id": "root"}})
    elif method == "skills/list":
        send(id=mid, result={"data": [{"skills": [{"name": "docs", "description": "Docs", "path": "/s/docs"}]}]})
    elif method in ("turn/start", "thread/compact/start", "thread/goal/set"):
        turns += 1
        id = "turn-%d" % turns
        if method == "thread/goal/set":
            # The goal starts to work before Codex answers.
            turn("started", id)
            send(id=mid, result={})
        else:
            send(id=mid, result={"turn": {"id": id}} if method == "turn/start" else {})
            turn("started", id)
        if method == "thread/compact/start":
            send(method="item/completed", params={"threadId": "root", "item": {"type": "contextCompaction", "id": "c"}})
        if "wait" in json.dumps(params):
            turn("started", "other", "child")
            turn("completed", "other", "child", status="completed")
            continue
        turn("completed", id, status="completed")
    elif method == "turn/steer":
        if "late" in json.dumps(params):
            send(id=mid, error={"code": -32600, "message": "no active turn to steer"})
        else:
            send(id=mid, result={"turnId": params["expectedTurnId"]})
    elif mid is not None:
        send(id=mid, result={})
"#,
    );
    let home = dir.path().join("home");
    fs::create_dir_all(home.join("prompts")).unwrap();
    fs::write(
        home.join("prompts/fix.md"),
        "---\ndescription: Fixes\n---\nFix $1 with $ARGUMENTS",
    )
    .unwrap();
    let mut start = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    let home = home.to_string_lossy().into_owned();
    start.env.insert("CODEX_HOME".to_owned(), home);
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    let commands = session.take_command_updates().unwrap().recv().await;
    let names: Vec<String> = commands.unwrap().into_iter().map(|own| own.name).collect();
    assert_eq!(names, ["compact", "docs", "goal", "prompts:fix"]);
    assert_eq!(session.list_commands().len(), 4);

    async fn turn(session: &mut ProviderSession) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
            match event.await.unwrap().unwrap() {
                AgentStreamEvent::TurnStarted { .. } => seen.push("started".to_owned()),
                AgentStreamEvent::Timeline { item, .. } => match *item {
                    AgentTimelineItem::AssistantMessage { text, .. } => seen.push(text),
                    AgentTimelineItem::Compaction { .. } => seen.push("compacted".to_owned()),
                    other => panic!("{other:?}"),
                },
                AgentStreamEvent::TurnCompleted { .. } => return seen,
                _ => {}
            }
        }
    }
    let requests = || -> Vec<Value> {
        let log = fs::read_to_string(dir.path().join("requests.jsonl")).unwrap();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let text = |text: &str| ClaudePromptInput::Text(text.to_owned());
    let skill = json!({"type": "skill", "name": "docs", "path": "/s/docs"});

    session.send_prompt(text("/compact")).await.unwrap();
    assert_eq!(turn(&mut session).await, ["started", "compacted"]);

    session.send_prompt(text("read /docs")).await.unwrap();
    turn(&mut session).await;
    session
        .send_prompt(text("/prompts:fix it /docs"))
        .await
        .unwrap();
    turn(&mut session).await;
    assert_eq!(
        requests(),
        [
            json!(["turn/start", [skill, {"type": "text", "text": "read $docs"}]]),
            json!(["turn/start", [skill, {"type": "text", "text": "Fix it with it $docs"}]]),
        ]
    );

    // The answer to the command is over before the goal's own turn starts.
    session.send_prompt(text("/goal ship")).await.unwrap();
    assert_eq!(turn(&mut session).await, ["started", "Goal set: ship\n\n"]);
    assert_eq!(turn(&mut session).await, ["started"]);
    let goal = json!({"threadId": "root", "objective": "ship", "status": "active"});
    assert_eq!(requests()[2], json!(["thread/goal/set", goal]));

    session.send_prompt(text("wait")).await.unwrap();
    session.steer("and this").await.unwrap();
    let steered = json!([{"type": "text", "text": "and this"}]);
    assert_eq!(requests()[4], json!(["turn/steer", steered]));
    for refused in ["/compact", "/prompts:fix it", "use /docs", "late"] {
        let error = session.steer(refused).await.unwrap_err();
        assert!(
            matches!(error, ClaudeError::CannotSteer { .. }),
            "{refused}: {error}"
        );
    }
    assert!(session.runs_beside_turn(&text("/goal clear")));
    assert!(!session.can_stop_runtime(), "a subagent ended its own turn");
    session.close().await.unwrap();
}

/// An older Codex cannot list its skills.
#[tokio::test]
async fn codex_skills_are_read_from_their_directories_without_a_list() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, sys

if "--version" in sys.argv:
    print("codex-cli 0.40.0")
    sys.exit()
for line in sys.stdin:
    msg = json.loads(line)
    answer = {"result": {"thread": {"id": "root"}} if msg.get("method") == "thread/start" else {}}
    if msg.get("method") == "skills/list":
        answer = {"error": {"code": -32600, "message": "unknown variant `skills/list`"}}
    if "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], **answer}), flush=True)
"#,
    );
    let repo = dir.path().join("repo");
    let cwd = repo.join("a/b");
    let home = dir.path().join("home");
    fs::create_dir_all(repo.join(".git")).unwrap();
    for (place, name, description) in [
        (cwd.join(".codex/skills"), "docs", "Nearest"),
        (repo.join("a/.codex/skills"), "above", "Above"),
        (repo.join(".codex/skills"), "docs", "Farther"),
        (home.join("skills"), "own", "Own"),
        (home.join("skills"), "bare", ""),
    ] {
        fs::create_dir_all(place.join(name)).unwrap();
        fs::write(
            place.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nRead"),
        )
        .unwrap();
    }
    fs::create_dir_all(&cwd).unwrap();
    let mut start = spec("codex", ProviderKind::Codex, script, &[], &cwd);
    let home = home.to_string_lossy().into_owned();
    start.env.insert("CODEX_HOME".to_owned(), home);
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    let commands = session.take_command_updates().unwrap().recv().await;
    let named: Vec<_> = commands
        .unwrap()
        .into_iter()
        .map(|own| (own.name, own.description))
        .collect();
    let named: Vec<_> = named
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    assert_eq!(named[0], ("above", "Above"));
    assert_eq!(named[1].0, "compact");
    assert_eq!(named[2..], [("docs", "Nearest"), ("own", "Own")]);
    session.close().await.unwrap();
}

/// Codex keeps the terminals of finished commands, and an idle stop would end them.
#[tokio::test]
async fn codex_can_stop_only_without_terminals_in_any_loaded_thread() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, os, sys

for line in sys.stdin:
    msg = json.loads(line)
    method, params = msg.get("method"), msg.get("params", {})
    result = {}
    if method == "thread/start":
        result = {"thread": {"id": "root"}}
    elif method == "thread/loaded/list":
        result = {"data": ["root", "child"]}
    elif method == "thread/backgroundTerminals/list":
        busy = params["threadId"] == "child" and os.path.exists("busy")
        result = {"data": [{}] if busy else [], "nextCursor": None}
    if "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#,
    );
    let start = spec("codex", ProviderKind::Codex, script, &[], dir.path());
    let mut session = CodexAgentSession::start(start).await.unwrap();
    assert!(session.confirm_can_stop_runtime().await);
    fs::write(dir.path().join("busy"), "").unwrap();
    assert!(!session.confirm_can_stop_runtime().await);
    session.close().await.unwrap();
}

#[tokio::test]
async fn opencode_can_stop_only_when_its_subagents_and_terminals_are_idle() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-opencode",
        r#"#!/usr/bin/env python3
import json, os, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse
if "--version" in sys.argv:
    print("1.4.0")
    sys.exit()

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def answer(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_POST(self):
        # Closing with the body unread resets the connection.
        self.rfile.read(int(self.headers["Content-Length"]))
        self.answer({"id": "root"})
    def do_GET(self):
        url = urlparse(self.path)
        other = parse_qs(url.query).get("directory") == ["/other"]
        if url.path == "/session/status":
            self.answer({"child": {"type": "busy"}} if other and os.path.exists("busy") else {"root": {"type": "idle"}})
        elif url.path == "/pty":
            self.answer([{"status": "running"}] if os.path.exists("terminal") else [{"status": "exited"}])
        elif url.path == "/session/root/children":
            self.answer([{"id": "child", "directory": "/other"}])
        else:
            self.answer([])
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#,
    );
    let start = spec("opencode", ProviderKind::OpenCode, script, &[], dir.path());
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    assert!(session.confirm_can_stop_runtime().await);
    for name in ["busy", "terminal"] {
        let file = dir.path().join(name);
        fs::write(&file, "").unwrap();
        assert!(!session.confirm_can_stop_runtime().await, "{name}");
        fs::remove_file(file).unwrap();
    }
    session.close().await.unwrap();
}

/// Answers `tools/call` with the arguments. The argument picks the transport.
const MCP_SERVER: &str = r#"#!/usr/bin/env python3
import json, queue, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

kind = sys.argv[1]
def log(entry):
    with open(kind + ".jsonl", "a") as file:
        file.write(json.dumps(entry) + "\n")

def reply(message):
    method, params = message.get("method"), message.get("params", {})
    if "id" not in message:
        return None
    result = {}
    if method == "initialize":
        result = {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": kind, "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo.it", "title": "Echo", "description": "",
                             "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        if params["arguments"].get("hang"):
            return None
        result = {"content": [{"type": "text", "text": kind + " " + json.dumps(params["arguments"])}]}
    return {"jsonrpc": "2.0", "id": message["id"], "result": result}

if kind == "stdio":
    for line in sys.stdin:
        message = json.loads(line)
        log(message)
        answer = reply(message)
        if answer:
            print(json.dumps(answer), flush=True)
    sys.exit()

stream = queue.Queue()
session = ["one"]

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def start(self, status, *headers):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()

    def do_GET(self):
        self.start(200, ("Content-Type", "text/event-stream"))
        self.wfile.write(b"event: endpoint\ndata: /messages?id=1\n\n")
        self.wfile.flush()
        while True:
            self.wfile.write(b"event: message\ndata: " + json.dumps(stream.get()).encode() + b"\n\n")
            self.wfile.flush()

    def do_DELETE(self):
        log({"delete": self.headers["Mcp-Session-Id"]})
        self.start(200)

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        log({"method": message["method"], "key": self.headers["X-Key"],
             "session": self.headers["Mcp-Session-Id"], "path": self.path})
        answer = reply(message)
        if kind == "sse":
            self.start(202, ("Content-Length", "0"))
            if answer:
                stream.put(answer)
            return
        if message["method"] == "tools/call" and session[0] == "one":
            session[0] = "two"
            return self.start(404, ("Content-Length", "0"))
        if not answer:
            return self.start(202, ("Content-Length", "0"))
        # Lists as plain JSON, everything else as an event stream.
        if message["method"] == "tools/list":
            body = json.dumps(answer).encode()
            self.start(200, ("Content-Type", "application/json"), ("Content-Length", str(len(body))))
        else:
            ping = {"jsonrpc": "2.0", "method": "notifications/message", "params": {}}
            body = "".join("event: message\ndata: %s\n\n" % json.dumps(m) for m in (ping, answer)).encode()
            self.start(200, ("Content-Type", "text/event-stream"), ("Mcp-Session-Id", session[0]),
                       ("Content-Length", str(len(body))))
        self.wfile.write(body)

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(server.server_port, flush=True)
threading.Thread(target=server.serve_forever, daemon=True).start()
sys.stdin.read()
"#;

/// Answers each prompt with the turn it names, the way Pi (`--settles`) or OMP ends it.
const TIMED_TURNS: &str = r#"#!/usr/bin/env python3
import json, sys, time

def send(obj):
    print(json.dumps(obj), flush=True)

settles = "--settles" in sys.argv
if not settles:
    send({"type": "ready", "protocolVersion": 2})
stopped = {"stopReason": "aborted", "errorMessage": "Request was aborted"}
for line in sys.stdin:
    msg = json.loads(line)
    kind, data = msg["type"], {}
    if kind == "abort" and settles:
        stopped = {"role": "assistant", "stopReason": "error", "errorMessage": "This operation was aborted"}
        send({"type": "agent_end", "willRetry": False, "messages": [stopped]})
        send({"type": "agent_settled"})
    if kind == "negotiate_protocol":
        data = {"protocolVersion": 2}
    elif kind == "get_state":
        data = {"sessionId": "s", "isStreaming": False}
    elif kind == "get_session_stats":
        data = {"tokens": {"input": 1200, "output": 30, "cacheRead": 800}, "cost": 0.5, "toolCalls": 1,
                "contextUsage": {"tokens": 2000, "contextWindow": 200000}}
    send({"id": msg["id"], "type": "response", "command": kind, "success": True, "data": data})
    if kind != "prompt":
        continue
    reply = {"role": "assistant", "model": "m", "stopReason": "stop", "timestamp": 1000,
             "durationMs": 2000, "duration": 2000, "content": [],
             "usage": {"input": 100, "output": 20, "cacheRead": 300, "cacheWrite": 0, "cost": {"total": 0.25}}}
    if msg["message"] == "fail":
        reply |= {"stopReason": "error", "errorMessage": "Overloaded"}
    elif msg["message"] == "stop":
        reply |= stopped
    send({"type": "agent_start"})
    if msg["message"] == "silent":
        continue
    if not settles:
        send({"type": "agent_end", "messages": [{"role": "custom", "content": "notice"}]})
        send({"type": "agent_start"})
    send({"type": "turn_start"})
    send({"type": "tool_execution_start", "toolCallId": "t", "toolName": "shot", "args": {}})
    time.sleep(0.12)
    send({"type": "tool_execution_end", "toolCallId": "t", "toolName": "shot", "result": {"content": [
        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}]}})
    send({"type": "message_start", "message": {"role": "assistant"}})
    send({"type": "message_end", "message": reply})
    if settles and msg["message"] == "stop":
        continue
    if settles:
        send({"type": "agent_end", "willRetry": False, "messages": [reply]})
        send({"type": "agent_settled"})
    else:
        send({"type": "agent_end", "isTerminal": False})
        send({"type": "agent_end"})
"#;

fn image_store(home: &Path) -> ProviderImageStore {
    let uid = fs::metadata(home).unwrap().uid();
    ProviderImageStore::new(home, uid, |_| Ok("image".to_owned()))
}

macro_rules! timed_turns {
    ($session:expr, $dir:expr) => {{
        let mut session = $session;
        session.set_image_store(image_store($dir));
        let mut ends = Vec::new();
        for prompt in ["silent", "fail", "stop", "work"] {
            session
                .send_prompt(ClaudePromptInput::Text(prompt.into()))
                .await
                .unwrap();
            if matches!(prompt, "silent" | "stop") {
                session.interrupt().await.unwrap();
            }
            let mut images = 0;
            loop {
                let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
                    .await
                    .unwrap()
                    .unwrap();
                match event {
                    AgentStreamEvent::Timeline { item, .. } => {
                        images += usize::from(matches!(
                            &*item,
                            AgentTimelineItem::AssistantMessage { text, .. } if text.contains("![")
                        ));
                    }
                    AgentStreamEvent::TurnFailed { error, .. } => {
                        ends.push(error);
                        break;
                    }
                    AgentStreamEvent::TurnCanceled { reason, .. } => {
                        ends.push(reason);
                        break;
                    }
                    AgentStreamEvent::TurnCompleted { metrics, .. } => {
                        let rows = metrics.unwrap().into_iter();
                        let rows = rows.filter(|row| row.label != "Elapsed" && row.label != "TTFT");
                        ends.extend(rows.map(|row| format!("{}={}", row.label, row.value)));
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(images, usize::from(prompt != "silent"), "{prompt}");
        }
        let mut session_rows = Vec::new();
        while session_rows.is_empty() {
            let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
                .await
                .unwrap()
                .unwrap();
            match event {
                AgentStreamEvent::UsageUpdated { usage, .. } => {
                    assert_eq!(usage.context_window_used_tokens, Some(2000.));
                }
                AgentStreamEvent::SessionMetricsUpdated { metrics, .. } => {
                    session_rows = metrics;
                }
                event => panic!("{event:?}"),
            }
        }
        let session_rows = session_rows.into_iter();
        ends.extend(session_rows.map(|row| format!("{}={}", row.label, row.value)));
        assert!(ends[6].starts_with("Tool time=0."), "{ends:?}");
        ends.remove(6);
        assert_eq!(
            ends,
            [
                "interrupted",
                "Overloaded (stopReason=error)",
                "interrupted",
                "Model=m",
                "Speed=~10 tok/s",
                "Model time=2.0s",
                "Tokens=100 ↑ · 20 ↓",
                "Cache=75%",
                "Cost=$0.250",
                "Tokens=1.2K ↑ · 30 ↓",
                "Cache (last reply)=75%",
                "Cost=$0.500",
                "Tool calls=1",
            ]
        );
    }};
}

/// Its command asks before it answers the prompt, the way a Pi extension does.
const PI_WITH_A_COMMAND: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    print(json.dumps(obj), flush=True)

prompt = None
for line in sys.stdin:
    msg = json.loads(line)
    kind = msg["type"]
    if kind == "prompt" and msg["message"] == "refuse":
        send({"id": msg["id"], "type": "response", "success": False, "error": "No key"})
    elif kind == "prompt" and msg["message"] == "status":
        send({"type": "message_end", "message": {"role": "custom", "content": [{"type": "text", "text": "hidden"}], "display": False}})
        send({"type": "message_end", "message": {"role": "custom", "content": [{"type": "text", "text": "all good"}]}})
        send({"id": msg["id"], "type": "response", "success": True})
    elif kind == "prompt" and msg["message"] == "late status":
        send({"id": msg["id"], "type": "response", "success": True})
        send({"type": "message_end", "message": {"role": "custom", "content": "still good"}})
    elif kind == "prompt":
        prompt = msg["id"]
        send({"type": "extension_ui_request", "id": "ui", "method": "confirm", "title": "Deploy?"})
    elif kind == "extension_ui_response":
        send({"type": "command_output", "text": "confirmed: %s" % msg["confirmed"]})
        send({"id": prompt, "type": "response", "success": True, "data": {"disposition": "handled"}})
    else:
        send({"id": msg["id"], "type": "response", "success": True, "data": {"sessionId": "s", "isStreaming": False}})
"#;

#[tokio::test]
async fn a_pi_command_can_ask_the_user_and_end_without_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(dir.path(), "pi", PI_WITH_A_COMMAND);
    let pi = spec("pi", ProviderKind::Pi, script, &[], dir.path());
    let mut session = PiAgentSession::start(pi).await.unwrap();
    let mut shown = Vec::new();
    for prompt in ["/deploy", "refuse", "status", "late status"] {
        session
            .send_prompt(ClaudePromptInput::Text(prompt.into()))
            .await
            .unwrap();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
                .await
                .unwrap()
                .unwrap();
            match event {
                AgentStreamEvent::PermissionRequested { request, .. } => {
                    assert_eq!(request.title.as_deref(), Some("Deploy?"));
                    let allow = |input: Value| {
                        serde_json::from_value(json!({"behavior": "allow", "updatedInput": input}))
                            .unwrap()
                    };
                    // An approval that picks nothing leaves the question open.
                    let vague = session.respond_permission(&request.id, allow(json!({})));
                    assert!(vague.await.is_err());
                    let yes = allow(json!({"answers": {"Response": "Yes"}}));
                    session.respond_permission(&request.id, yes).await.unwrap();
                }
                AgentStreamEvent::Timeline { item, .. } => {
                    let item = json!(*item);
                    let text = item["text"].as_str().or(item["detail"]["text"].as_str());
                    shown.push(text.unwrap().to_owned());
                }
                AgentStreamEvent::TurnFailed { error, .. } => {
                    shown.push(error);
                    break;
                }
                AgentStreamEvent::TurnCompleted { .. } => break,
                event => panic!("{event:?}"),
            }
        }
    }
    assert_eq!(
        shown,
        ["confirmed: True", "No key", "all good", "still good"]
    );
    session.close().await.unwrap();
}

fn stored(prompts: &[(&str, &str)]) -> Vec<StoredPrompt> {
    let prompts = prompts.iter().map(|(id, text)| StoredPrompt {
        id: (*id).to_owned(),
        turn_id: None,
        text: (*text).to_owned(),
    });
    prompts.collect()
}

fn at_target(session: &str) -> ClaudeRewindOutcome {
    ClaudeRewindOutcome::Applied {
        cut: ClaudeRewindCut::AtTarget,
        new_session_id: session.to_owned(),
    }
}

/// Pi goes back with a command of the extension that Paseo loads.
#[tokio::test]
async fn pi_goes_back_to_an_earlier_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-pi",
        r#"#!/usr/bin/env python3
import json, sys
def send(value):
    print(json.dumps(value), flush=True)
if "--version" in sys.argv:
    print("1.11.0")
    sys.exit()
entries = [{"id": "e1", "text": "one"}, {"id": "e2", "text": "two"}]
loaded = "paseo_tree" in open(sys.argv[sys.argv.index("--extension") + 1]).read()
for line in sys.stdin:
    message = json.loads(line)
    kind, data = message["type"], {}
    if kind == "get_state":
        data = {"sessionId": "pi-1"}
    send({"id": message.get("id"), "type": "response", "command": kind, "success": True, "data": data})
    if kind == "prompt" and loaded:
        name, args = message["message"].split(" ", 1)
        args = json.loads(args)
        result = {"result": entries}
        if name == "/paseo_tree":
            ids = [entry["id"] for entry in entries]
            if args["targetId"] in ids:
                entries = entries[:ids.index(args["targetId"])]
                result = {"result": None}
            else:
                result = {"error": "Entry not found"}
        send({"type": "extension_ui_request", "id": "n", "method": "notify", "notifyType": "info",
            "message": "PASEO_COMMAND_RESULT " + json.dumps({"requestId": args["requestId"], **result})})
"#,
    );
    let pi = spec("pi", ProviderKind::Pi, script, &[], dir.path());
    let mut session = PiAgentSession::start(pi).await.unwrap();
    assert!(session.capabilities().supports_rewind_conversation);
    let prompts = session.stored_prompts().await.unwrap();
    assert_eq!(prompts, stored(&[("e1", "one"), ("e2", "two")]));
    assert_eq!(session.rewind("e2").await, at_target("pi-1"));
    let prompts = session.stored_prompts().await.unwrap();
    assert_eq!(prompts, stored(&[("e1", "one")]));
    assert_eq!(
        session.rewind("gone").await,
        ClaudeRewindOutcome::Unknown("Entry not found".to_owned())
    );
    // The commands are not turns, and nobody sees their results.
    assert!(session.try_next_event().is_none());
    session.close().await.unwrap();
}

/// OMP continues in a new session.
#[tokio::test]
async fn omp_goes_back_in_a_branch() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-omp",
        r#"#!/usr/bin/env python3
import json, sys
def send(value):
    print(json.dumps(value), flush=True)
if "--version" in sys.argv:
    print("18.3.0")
    sys.exit()
session = "omp-1"
send({"type": "ready"})
for line in sys.stdin:
    message = json.loads(line)
    kind, data = message["type"], {}
    if kind == "get_state":
        data = {"sessionId": session, "sessionFile": "/sessions/" + session + ".jsonl"}
    elif kind == "get_branch_messages":
        data = {"messages": [{"entryId": "e1", "text": "one"}]}
    elif kind == "branch":
        data = {"text": "one", "cancelled": message["entryId"] == "kept"}
        if not data["cancelled"]:
            session = "omp-2"
    send({"id": message.get("id"), "type": "response", "command": kind, "success": True, "data": data})
"#,
    );
    let omp = spec("omp", ProviderKind::Omp, script, &[], dir.path());
    let mut session = OmpAgentSession::start(omp).await.unwrap();
    let prompts = session.stored_prompts().await.unwrap();
    assert_eq!(prompts, stored(&[("e1", "one")]));
    assert_eq!(
        session.rewind("kept").await,
        ClaudeRewindOutcome::NotApplied("OMP branch was cancelled".to_owned())
    );
    assert_eq!(session.session_id().as_deref(), Some("omp-1"));
    assert_eq!(session.rewind("e1").await, at_target("omp-2"));
    assert_eq!(session.session_id().as_deref(), Some("omp-2"));
    assert_eq!(
        session.native_handle(),
        Some(json!("/sessions/omp-2.jsonl"))
    );
    session.close().await.unwrap();
}

/// OpenCode takes the files back too, and archives a session without an agent.
#[tokio::test]
async fn opencode_reverts_and_archives_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-opencode",
        r#"#!/usr/bin/env python3
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if "--version" in sys.argv:
    print("1.2.3")
    sys.exit()

session = {"id": "ses_1"}
def said(id, role, text):
    return {"info": {"id": id, "role": role}, "parts": [
        {"type": "text", "text": "context", "synthetic": True}, {"type": "text", "text": text}]}
messages = [said("m1", "user", "one"), said("m2", "assistant", "Hi"), said("m3", "user", "two"),
    {"info": {"id": "m4", "role": "user"}, "parts": [{"type": "file", "mime": "image/png"}]},
    {"info": {"id": "m5", "role": "user"}, "parts": [{"type": "compaction"}]}]

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def answer(self, value):
        reply = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)
    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/session/ses_1/message":
            self.answer(messages)
        elif path == "/session/ses_1":
            self.answer(session)
        else:
            self.send_response(200)
            self.end_headers()
    def change(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if self.path.startswith("/session/ses_1/revert?directory="):
            session["revert"] = body
        elif self.command == "PATCH":
            with open("patches.jsonl", "a") as log:
                log.write(json.dumps([self.path.split("?")[0], body]) + "\n")
        self.answer(session)
    do_POST = do_PATCH = change

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#,
    );
    let s = spec(
        "opencode",
        ProviderKind::OpenCode,
        script.clone(),
        &[],
        dir.path(),
    );
    let mut session = ProviderSession::start_non_claude(s).await.unwrap();
    assert!(session.capabilities().supports_rewind_both);
    let prompts = session.stored_prompts().await.unwrap().unwrap();
    assert_eq!(prompts, stored(&[("m1", "one"), ("m3", "two"), ("m4", "")]));
    let rewound = session.rewind("m3", AgentRewindMode::Both).await;
    assert_eq!(rewound, at_target("ses_1"));
    let prompts = session.stored_prompts().await.unwrap().unwrap();
    assert_eq!(prompts, stored(&[("m1", "one")]));
    session.close().await.unwrap();

    let overrides = ProviderOverrideInput {
        command: Some(vec![script.to_string_lossy().into_owned()]),
        ..Default::default()
    };
    let overrides = BTreeMap::from([("opencode".to_owned(), overrides)]);
    let registry = resolve_provider_registry(&overrides);
    let provider = registry.iter().find(|p| p.id == "opencode").unwrap();
    for archived in [true, false] {
        archive_native_session(provider, "ses_1", dir.path(), archived)
            .await
            .unwrap();
    }
    let patches: Vec<Value> = fs::read_to_string(dir.path().join("patches.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0][0], "/session/ses_1");
    assert!(patches[0][1]["time"]["archived"].as_u64().unwrap() > 0);
    assert_eq!(patches[1][1], json!({"time": {"archived": 0}}));
}

#[tokio::test]
async fn pi_and_omp_measure_their_turns_and_tell_how_they_ended() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(dir.path(), "timed", TIMED_TURNS);
    let args = &["--settles"];
    let pi = spec("pi", ProviderKind::Pi, script.clone(), args, dir.path());
    timed_turns!(PiAgentSession::start(pi).await.unwrap(), dir.path());
    let omp = spec("omp", ProviderKind::Omp, script, &[], dir.path());
    timed_turns!(OmpAgentSession::start(omp).await.unwrap(), dir.path());
}

/// Calls each of Paseo's tools once a prompt arrives, then lets the last call hang and stops it.
const OMP_WITH_HOST_TOOLS: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    print(json.dumps(obj), flush=True)

extension = open(sys.argv[sys.argv.index("--extension") + 1]).read()
send({"type": "ready", "protocolVersion": 2})
tools, left = [], []
def call_next():
    if left:
        tool = left.pop(0)
        send({"type": "tool_execution_start", "toolCallId": tool["name"], "toolName": tool["name"], "args": {"n": 1}})
        send({"type": "host_tool_call", "id": tool["name"], "toolCallId": tool["name"], "toolName": tool["name"], "arguments": {"n": 1}})
        return
    stdio = next(tool["name"] for tool in tools if tool["name"].startswith("mcp_stdio"))
    send({"type": "host_tool_call", "id": "hung", "toolCallId": "hung", "toolName": stdio, "arguments": {"hang": True}})
    send({"type": "host_tool_cancel", "id": "x", "targetId": "hung"})
    send({"type": "agent_end", "messages": [{"role": "assistant", "stopReason": "stop"}]})
for line in sys.stdin:
    msg = json.loads(line)
    kind, data = msg["type"], {}
    if kind == "host_tool_result":
        send({"type": "tool_execution_end", "toolCallId": msg["id"], "toolName": msg["id"], "result": msg["result"]})
        call_next()
        continue
    if kind == "negotiate_protocol":
        data = {"protocolVersion": 2}
    elif kind == "get_state":
        data = {"sessionId": "omp-1", "isStreaming": False}
    elif kind == "set_host_tools":
        tools = msg["tools"]
        json.dump({"tools": tools, "extension": extension}, open("host.json", "w"))
        data = {"toolNames": [tool["name"] for tool in tools]}
    send({"id": msg["id"], "type": "response", "command": kind, "success": True, "data": data})
    if kind == "prompt":
        send({"type": "agent_start"})
        left = list(tools)
        call_next()
"#;

#[tokio::test]
async fn omp_reaches_mcp_servers_through_tools_that_paseo_runs() {
    let dir = tempfile::tempdir().unwrap();
    let server = write_exec(dir.path(), "mcp-server", MCP_SERVER);
    let listen = |kind: &str| {
        let mut child = std::process::Command::new(&server)
            .arg(kind)
            .current_dir(dir.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        let stdout = child.stdout.take().unwrap();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut port).unwrap();
        // The server ends with its stdin.
        (child, port.trim().to_owned())
    };
    let (mut http, http_port) = listen("http");
    let (mut sse, sse_port) = listen("sse");
    let (mut own, own_port) = listen("own");
    let read = |name: &str| -> Vec<Value> {
        fs::read_to_string(dir.path().join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };

    let omp = write_exec(dir.path(), "fake-omp", OMP_WITH_HOST_TOOLS);
    let mut s = spec("omp", ProviderKind::Omp, omp, &[], dir.path());
    s.system_prompt = Some("Be brief".to_owned());
    s.mcp_servers = BTreeMap::from([
        (
            "gone".to_owned(),
            json!({"type": "stdio", "command": dir.path().join("missing")}),
        ),
        (
            "http".to_owned(),
            json!({"type": "http", "url": format!("http://127.0.0.1:{http_port}/mcp"), "headers": {"X-Key": "k\"1"}}),
        ),
        (
            "paseo".to_owned(),
            json!({"type": "http", "url": format!("http://127.0.0.1:{own_port}/mcp/agents?callerAgentId=a")}),
        ),
        (
            "sse".to_owned(),
            json!({"type": "sse", "url": format!("http://127.0.0.1:{sse_port}/sse"), "headers": {"X-Key": "k2"}}),
        ),
        (
            "stdio".to_owned(),
            json!({"type": "stdio", "command": "./mcp-server", "args": ["stdio"]}),
        ),
    ]);
    let mut session = OmpAgentSession::start(s).await.unwrap();
    let host: Value =
        serde_json::from_slice(&fs::read(dir.path().join("host.json")).unwrap()).unwrap();
    let extension = host["extension"].as_str().unwrap();
    assert!(extension.contains(r#"const append = "Be brief";"#));
    let tools = host["tools"].as_array().unwrap();
    let labels: Vec<_> = tools.iter().map(|tool| tool["label"].clone()).collect();
    assert_eq!(
        labels,
        ["http / echo.it", "Echo", "sse / echo.it", "stdio / echo.it"]
    );
    // Upstream names the tool the same way: sha256("http\0echo.it").
    let name = tools[0]["name"].as_str().unwrap();
    assert!(
        name.starts_with("mcp_http__echo_it_") && name.len() == 30,
        "{name}"
    );
    assert_eq!(tools[1]["name"], "echo.it");
    assert_eq!(tools[0]["description"], "echo.it from http");

    session
        .send_prompt(ClaudePromptInput::Text("hi".into()))
        .await
        .unwrap();
    let mut calls = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
        match event.await.unwrap().unwrap() {
            AgentStreamEvent::Timeline { item, .. } => {
                let item = serde_json::to_value(&*item).unwrap();
                if item["status"] == "completed" {
                    calls.push(item);
                }
            }
            AgentStreamEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    let shown: Vec<_> = calls
        .iter()
        .map(|item| (item["name"].as_str().unwrap(), &item["mcp"]))
        .collect();
    let identity = |server: &str| json!({"server": server, "tool": "echo.it"});
    assert_eq!(
        shown,
        [
            ("http / echo.it", &identity("http")),
            ("echo.it", &Value::Null),
            ("sse / echo.it", &identity("sse")),
            ("stdio / echo.it", &identity("stdio")),
        ]
    );
    for (call, kind) in calls.iter().zip(["http", "own", "sse", "stdio"]) {
        assert_eq!(call["detail"]["input"], json!({"n": 1}));
        let output = call["detail"]["output"].to_string();
        assert!(output.contains(&format!("{kind} {{")), "{call}");
    }

    // The cancelled call reaches the server as a notification.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !read("stdio.jsonl")
        .iter()
        .any(|message| message["method"] == "notifications/cancelled")
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    session.close().await.unwrap();
    let http_log = read("http.jsonl");
    assert!(
        http_log[..http_log.len() - 1]
            .iter()
            .all(|entry| entry["key"] == "k\"1")
    );
    // The server forgot the first session, so the call went out again in a second one.
    let steps: Vec<_> = http_log
        .iter()
        .map(|entry| (entry["method"].as_str(), entry["session"].as_str()))
        .collect();
    assert_eq!(
        steps,
        [
            (Some("initialize"), None),
            (Some("notifications/initialized"), Some("one")),
            (Some("tools/list"), Some("one")),
            (Some("tools/call"), Some("one")),
            (Some("initialize"), None),
            (Some("notifications/initialized"), Some("two")),
            (Some("tools/list"), Some("two")),
            (Some("tools/call"), Some("two")),
            (None, None),
        ]
    );
    assert_eq!(http_log.last().unwrap()["delete"], "two");
    assert_eq!(read("sse.jsonl").last().unwrap()["path"], "/messages?id=1");
    for child in [&mut http, &mut sse, &mut own] {
        drop(child.stdin.take());
        child.wait().unwrap();
    }
}

/// Codex keeps the instructions of a thread's start, so only a change is told.
#[tokio::test]
async fn codex_tells_a_resumed_thread_about_changed_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-codex",
        r#"#!/usr/bin/env python3
import json, os, sys
log = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "injected"), "a")
for line in sys.stdin:
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "thread/inject_items":
        log.write(json.dumps(msg["params"]) + "\n")
        log.flush()
    if mid is not None:
        result = {"userAgent": os.environ["AGENT"]} if method == "initialize" else {"thread": {"id": "root"}}
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)
"#,
    );
    let injected = || -> Vec<Value> {
        let log = std::fs::read_to_string(dir.path().join("injected")).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let open = async |agent: &str, prompt: &str, resumed: bool, receipt: Option<Value>| {
        let mut start = spec(
            "codex",
            ProviderKind::Codex,
            script.clone(),
            &[],
            dir.path(),
        );
        start.env.insert("AGENT".to_owned(), agent.to_owned());
        start.system_prompt = Some(prompt.to_owned());
        start.resume_session_id = resumed.then(|| "root".to_owned());
        start.instruction_receipt = receipt;
        let mut session = ProviderSession::start_non_claude(start).await?;
        let receipt = session.instruction_receipt();
        session.close().await.unwrap();
        Ok::<_, String>(receipt)
    };
    let new = "codex/0.130.0";
    let first = open(new, "Be brief", false, None).await.unwrap();
    assert_eq!(first.as_ref().unwrap()["threadId"], "root");
    let same = open(new, "Be brief", true, first.clone()).await.unwrap();
    assert_eq!(same, first);
    assert!(injected().is_empty());

    let changed = open(new, "Be kind", true, first.clone()).await.unwrap();
    assert_ne!(changed, first);
    let told = injected();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["items"][0]["role"], "developer");
    let text = told[0]["items"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(r#"{"version":1,"instructions":"Be kind"}"#),
        "{text}"
    );
    // A thread from before receipts is told as well.
    open(new, "Be kind", true, None).await.unwrap();
    assert_eq!(injected().len(), 2);

    let old = "codex/0.120.0";
    let error = open(old, "Be brief", true, changed).await.unwrap_err();
    assert!(error.to_string().contains("0.121.0"), "{error}");
    open(old, "", true, None).await.unwrap_err();
    open(old, "Be brief", false, None).await.unwrap();
    assert_eq!(injected().len(), 2);
    let mut start = spec(
        "codex",
        ProviderKind::Codex,
        script.clone(),
        &[],
        dir.path(),
    );
    start.env.insert("AGENT".to_owned(), old.to_owned());
    start.plugin_instructions = true;
    let error = ProviderSession::start_non_claude(start)
        .await
        .err()
        .unwrap();
    assert!(error.contains("0.121.0"), "{error}");
}

#[tokio::test]
async fn pi_catalog_marks_the_model_that_new_sessions_start_on() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_exec(
        dir.path(),
        "fake-pi",
        r#"#!/usr/bin/env python3
import json, sys
models = [{"provider": p, "id": "same", "name": p} for p in ("one", "two")]
for line in sys.stdin:
    msg = json.loads(line)
    data = {"get_state": {"sessionId": "pi-1", "model": models[1]}, "get_available_models": {"models": models}}
    print(json.dumps({"id": msg["id"], "type": "response", "command": msg["type"], "success": True,
                      "data": data[msg["type"]]}), flush=True)
"#,
    );
    let command = [script.to_string_lossy().into_owned()];
    let env = BTreeMap::new();
    let catalog =
        paseo_agent::providers::discover_pi_catalog("pi", &command, &env, Some(dir.path())).await;
    let models = catalog.unwrap().models;
    let models: Vec<_> = models.iter().map(|m| (&*m.id, m.is_default)).collect();
    assert_eq!(models, [("one/same", None), ("two/same", Some(true))]);
}
