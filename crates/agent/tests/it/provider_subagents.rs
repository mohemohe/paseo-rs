//! The subagents of providers other than Claude, through fake CLIs.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_agent::providers::{
    ProviderKind, ProviderLaunchSpec, ProviderOverrideInput, ProviderSession,
    read_importable_session, resolve_provider_registry,
};
use paseo_agent::{ClaudeError, ClaudePromptInput, ProviderImageStore};
use paseo_protocol::{AgentPermissionResponse, AgentStreamEvent, AgentTimelineItem};
use serde_json::json;

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/usr/bin/env python3\n{body}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn spec(kind: ProviderKind, id: &str, executable: PathBuf, cwd: &Path) -> ProviderLaunchSpec {
    ProviderLaunchSpec {
        provider_id: id.to_owned(),
        label: "Test".to_owned(),
        kind,
        executable,
        args: Vec::new(),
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

fn item_line(item: &AgentTimelineItem) -> String {
    let item = json!(item);
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
    match item["type"].as_str().unwrap() {
        "tool_call" => {
            let kind = item["detail"]["subAgentType"].as_str();
            let name = kind.map_or_else(|| text("name"), |kind| format!("<{kind}>"));
            format!("{name} {} {}", text("callId"), text("status"))
        }
        kind => format!("{kind} {}{}", text("text"), text("status")),
    }
}

/// `None` for an event that has nothing to do with rows or subagents.
fn line(event: &AgentStreamEvent) -> Option<String> {
    Some(match event {
        AgentStreamEvent::Timeline { item, .. } => item_line(item),
        AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
            let state = json!(subagent);
            let field = |key: &str| state[key].as_str().unwrap_or("-").to_owned();
            format!(
                "+{} {} parent={} call={} title={}",
                field("id"),
                field("status"),
                field("parentSubagentId"),
                field("toolCallId"),
                field("title"),
            )
        }
        AgentStreamEvent::ProviderSubagentTimeline {
            subagent_id, item, ..
        } => format!("{subagent_id}: {}", item_line(item)),
        AgentStreamEvent::TurnCompleted { .. } => "end".to_owned(),
        _ => return None,
    })
}

/// What a turn reports.
async fn turn(session: &mut ProviderSession, prompt: &str) -> Vec<String> {
    let prompt = ClaudePromptInput::Text(prompt.to_owned());
    session.send_prompt(prompt).await.unwrap();
    let mut lines = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
        let event = event.await.unwrap_or_else(|_| panic!("stuck: {lines:#?}"));
        if let Some(line) = line(&event.unwrap()) {
            if line == "end" {
                return lines;
            }
            lines.push(line);
        }
    }
}

const CODEX: &str = r#"
import json, os, sys

if "--version" in sys.argv:
    print("codex-cli 0.156.0")
    sys.exit()

def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)
def report(method, thread, **params):
    send(method=method, params={"threadId": thread, **params})
def item(thread, state, type, id, **more):
    report("item/" + state, thread, item={"type": type, "id": id, **more})
def turn(thread, state, id, **more):
    report("turn/" + state, thread, turn={"id": id, **more})
def user(id, text):
    return {"type": "userMessage", "id": id, "content": [{"type": "text", "text": text}]}
def activity(id, kind, thread, path):
    return {"type": "subAgentActivity", "id": id, "kind": kind, "agentThreadId": thread, "agentPath": path}
def collab(id, tool, receivers, states={}, **more):
    return {"type": "collabAgentToolCall", "id": id, "tool": tool, "status": "completed",
            "receiverThreadIds": receivers, "agentsStates": {k: {"status": v} for k, v in states.items()}, **more}

HISTORY = {
    "root": [("completed", [
        user("u1", "review"),
        activity("a1", "started", "child", "/root/code_reviewer"),
        activity("a2", "interacted", "child", "/root/code_reviewer"),
        collab("s1", "spawnAgent", ["legacy"], {"legacy": "pendingInit"}, prompt="dig"),
        collab("s2", "spawnAgent", ["paged"], {"paged": "running"}, prompt="page"),
        collab("w1", "wait", ["child"], {"child": "completed"}),
        {"type": "agentMessage", "id": "m1", "text": "all done"},
    ])],
    "child": [("completed", [
        user("u2", "look"),
        activity("n1", "started", "nested", "/root/code_reviewer/helper"),
        {"type": "agentMessage", "id": "m2", "text": "fine"},
    ])],
    "nested": [("completed", [{"type": "agentMessage", "id": "m3", "text": "helped"}])],
    "legacy": [("completed", [{"type": "agentMessage", "id": "m4", "text": "oops"}]), ("failed", [])],
    "paged": [("completed", [{"type": "agentMessage", "id": "m5", "text": "half"}]), ("interrupted", [])],
}

def script(prompt):
    if "spawn" in prompt:
        # The thread starts to report before the call that names it.
        send(method="thread/started", params={"thread": {"id": "child"}})
        turn("child", "started", "c1")
        item("child", "completed", **user("cu", "look"))
        report("item/agentMessage/delta", "child", itemId="cm", delta="fi")
        for state in ("started", "completed"):
            report("item/" + state, "root", item=activity("a1", "started", "child", "/root/code_reviewer"))
        item("child", "completed", "agentMessage", "cm", text="fine")
        item("child", "started", "commandExecution", "cc", command="ls")
        item("child", "started", **activity("n1", "started", "nested", "/root/code_reviewer/helper"))
        item("nested", "completed", "agentMessage", "nm", text="helped")
        turn("nested", "completed", "n1", status="completed")
        turn("child", "completed", "c1", status="completed")
        report("item/started", "root", item=collab("w1", "wait", ["child"]))
        report("item/completed", "root", item=collab("w1", "wait", ["child"], {"child": "completed"}))
        item("root", "completed", "agentMessage", "m1", text="all done")
    elif "more" in prompt:
        report("item/completed", "root", item=activity("a3", "interacted", "child", "/root/code_reviewer"))
        turn("child", "started", "c2")
        turn("child", "completed", "c2", status="failed")
    elif "die" in prompt:
        turn("child", "started", "c3")
        turn("root", "completed", "t", status="completed")
        os._exit(1)

for line in sys.stdin:
    msg = json.loads(line)
    method, params, mid = msg.get("method"), msg.get("params", {}), msg.get("id")
    if method == "thread/start":
        send(id=mid, result={"thread": {"id": "root"}})
    elif method == "thread/resume":
        send(id=mid, result={"thread": {"id": params["threadId"]}})
    elif method == "thread/read":
        thread = {"id": params["threadId"], "cwd": "/w"}
        if params["threadId"] == "paged":
            thread["historyMode"] = "paginated"
            assert not params["includeTurns"]
        if params["includeTurns"]:
            thread["turns"] = [
                {"id": "t%d" % i, "status": status, "startedAt": 1709210096, "completedAt": 1709210100, "items": items}
                for i, (status, items) in enumerate(HISTORY[params["threadId"]])]
        send(id=mid, result={"thread": thread})
    elif method == "thread/items/list":
        turns = HISTORY[params["threadId"]]
        send(id=mid, result={"data": [{"turnId": "t%d" % i, "item": item, "startedAtMs": 1709210096000}
                                      for i, (_, items) in enumerate(turns) for item in items]})
    elif method == "thread/turns/list":
        send(id=mid, result={"data": [{"status": HISTORY[params["threadId"]][-1][0]}]})
    elif method == "turn/start":
        send(id=mid, result={"turn": {"id": "t"}})
        turn("root", "started", "t")
        script(json.dumps(params["input"]))
        turn("root", "completed", "t", status="completed")
    elif mid is not None:
        send(id=mid, result={})
"#;

#[tokio::test]
async fn codex_shows_what_its_subagents_do() {
    let dir = tempfile::tempdir().unwrap();
    let script = script(dir.path(), "fake-codex", CODEX);
    let start = spec(ProviderKind::Codex, "codex", script, dir.path());
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();

    assert_eq!(
        turn(&mut session, "spawn").await,
        [
            "+child running parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 running",
            "child: user_message look",
            "child: assistant_message fi",
            "child: assistant_message ne",
            "child: shell cc running",
            "+nested running parent=child call=n1 title=Code reviewer / Helper",
            "child: <Code reviewer / Helper> n1 running",
            "nested: assistant_message helped",
            "+nested completed parent=child call=n1 title=Code reviewer / Helper",
            "child: <Code reviewer / Helper> n1 completed",
            "+child completed parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 completed",
            "assistant_message all done",
        ]
    );
    assert_eq!(
        turn(&mut session, "more").await,
        [
            "+child running parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 running",
            "+child failed parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 failed",
        ]
    );
    turn(&mut session, "die").await;
    let last = async {
        while let Some(event) = session.next_event().await {
            if line(&event).is_some_and(|line| line.starts_with("+child canceled")) {
                return;
            }
        }
        panic!("the subagent of a dead Codex goes on");
    };
    tokio::time::timeout(Duration::from_secs(10), last)
        .await
        .unwrap();
}

#[tokio::test]
async fn codex_restores_the_subagents_of_a_thread() {
    let dir = tempfile::tempdir().unwrap();
    let script = script(dir.path(), "fake-codex", CODEX);
    let input = ProviderOverrideInput {
        command: Some(vec![script.to_string_lossy().into_owned()]),
        enabled: Some(true),
        ..ProviderOverrideInput::default()
    };
    let registry = resolve_provider_registry(&BTreeMap::from([("codex".to_owned(), input)]));
    let provider = registry.iter().find(|own| own.id == "codex").unwrap();
    let imported = read_importable_session(provider, "root", dir.path(), None)
        .await
        .unwrap();
    let rows: Vec<String> = imported
        .history
        .iter()
        .map(|entry| item_line(&entry.item))
        .collect();
    assert_eq!(
        rows,
        [
            "user_message review",
            "<Code reviewer> a1 completed",
            "<Sub-agent> s1 failed",
            "<Sub-agent> s2 canceled",
            "assistant_message all done",
        ]
    );
    let children: Vec<String> = imported
        .children
        .iter()
        .filter_map(|entry| line(&entry.event))
        .collect();
    assert_eq!(
        children,
        [
            "+child completed parent=- call=a1 title=Code reviewer",
            "child: user_message look",
            "child: <Code reviewer / Helper> n1 completed",
            "child: assistant_message fine",
            "+legacy failed parent=- call=s1 title=Sub-agent",
            "legacy: assistant_message oops",
            "+paged canceled parent=- call=s2 title=Sub-agent",
            "paged: assistant_message half",
            "+nested completed parent=child call=n1 title=Code reviewer / Helper",
            "nested: assistant_message helped",
        ]
    );
    assert!(imported.children.iter().all(|e| e.timestamp.is_some()));

    // A resumed session has the same ones and follows them on.
    let mut start = spec(ProviderKind::Codex, "codex", script, dir.path());
    start.resume_session_id = Some("root".to_owned());
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    let mut history = session.take_child_history().unwrap();
    let restored = tokio::time::timeout(Duration::from_secs(10), history.recv());
    assert_eq!(restored.await.unwrap().unwrap(), imported.children);
    assert_eq!(
        turn(&mut session, "more").await,
        [
            "+child running parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 running",
            "+child failed parent=- call=a1 title=Code reviewer",
            "<Code reviewer> a1 failed",
        ]
    );
    session.close().await.unwrap();
}

const OMP: &str = r#"
import json, sys

def send(**frame):
    print(json.dumps(frame), flush=True)
def task(state, **more):
    send(type="tool_execution_" + state, toolCallId="call", toolName="task", **more)
def lifecycle(status, **more):
    send(type="subagent_lifecycle", payload={"id": "0-Scout", "agent": "explore", "status": status,
        "index": 0, "parentToolCallId": "call", **more})
def said(role, **more):
    send(type="subagent_event", payload={"id": "0-Scout", "event": {"type": "message_end", "message": {"role": role, **more}}})

send(type="ready")
for line in sys.stdin:
    msg = json.loads(line)
    kind = msg["type"]
    if kind == "set_subagent_subscription" and msg["level"] == "events" and "old" in sys.argv:
        send(type="response", id=msg["id"], command=kind, success=False, error="Unknown level")
        continue
    data = {"sessionId": "s", "sessionFile": sys.argv[1]} if kind == "get_state" else {}
    send(type="response", id=msg["id"], command=kind, success=True, data=data)
    if kind != "prompt":
        continue
    send(type="agent_start")
    task("start", args={"agent": "explore", "tasks": [{"name": "Scout"}]})
    lifecycle("started", description="Find it", sessionFile="/s/0-Scout.jsonl")
    for _ in range(2):
        send(type="subagent_progress", payload={"index": 0, "agent": "explore", "task": "x", "parentToolCallId": "call",
            "progress": {"id": "0-Scout", "status": "running", "resolvedModel": "p/m"}})
    said("user", content="look")
    said("assistant", content=[{"type": "text", "text": "ok"},
        {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}])
    said("toolResult", toolCallId="c1", toolName="bash", content=[{"type": "text", "text": "a.txt"}])
    stop = "error" if "fail" in json.dumps(msg) else "stop"
    if stop == "stop":
        lifecycle("completed")
        task("end", result={"content": [{"type": "text", "text": "found"}]}, isError=False)
    last = {"role": "assistant", "content": [{"type": "text", "text": "done"}], "stopReason": stop}
    if stop == "error":
        last["errorMessage"] = "broken"
    send(type="agent_end", messages=[last])
"#;

#[tokio::test]
async fn omp_shows_and_restores_what_its_subagents_do() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("2024_s.jsonl");
    let children = dir.path().join("2024_s");
    fs::create_dir(&children).unwrap();
    let write = |path: &Path, session: &str, messages: &[serde_json::Value]| {
        let time = "2024-02-29T12:34:56.000Z";
        let mut lines = vec![
            json!({"type": "session", "version": 3, "id": session, "cwd": "/w",
            "timestamp": time}),
        ];
        for (index, message) in messages.iter().enumerate() {
            lines.push(json!({"type": "message", "id": format!("e{index}"), "timestamp": time,
                "parentId": index.checked_sub(1).map(|index| format!("e{index}")), "message": message}));
        }
        let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
        fs::write(path, lines.join("\n")).unwrap();
    };
    write(
        &file,
        "s",
        &[
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": "old", "name": "task",
                "arguments": {"agent": "review", "task": "Read"}}]}),
            json!({"role": "toolResult", "toolCallId": "old", "toolName": "task", "content": [],
                "details": {"results": [{"id": "1-Reader", "exitCode": 1}, {"id": "../../gone", "aborted": true}]}}),
        ],
    );
    let hash = "a".repeat(64);
    let agent = dir.path().join(".omp/profiles/work/agent");
    fs::create_dir_all(agent.join("blobs")).unwrap();
    fs::write(agent.join("blobs").join(&hash), "hi").unwrap();
    write(
        &children.join("1-Reader.jsonl"),
        "child",
        &[
            json!({"role": "user", "content": "read"}),
            json!({"role": "assistant", "provider": "p", "model": "m",
                "content": [{"type": "text", "text": "cannot"}]}),
            json!({"role": "toolResult", "toolCallId": "x", "toolName": "read", "content": [
                {"type": "image", "data": format!("blob:sha256:{hash}"), "mimeType": "image/png"}]}),
        ],
    );

    let script = script(dir.path(), "fake-omp", OMP);
    let mut start = spec(ProviderKind::Omp, "omp", script, dir.path());
    start.args = vec![
        file.to_string_lossy().into_owned(),
        "--profile=work".to_owned(),
    ];
    let home = dir.path().to_string_lossy().into_owned();
    start.env.insert("HOME".to_owned(), home);
    start.env.insert("XDG_DATA_HOME".to_owned(), String::new());
    start.resume_session_id = Some("s".to_owned());
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    let uid = fs::metadata(dir.path()).unwrap().uid();
    session.set_image_store(ProviderImageStore::new(dir.path(), uid, |_| {
        Ok("image".to_owned())
    }));
    let mut history = session.take_child_history().unwrap();
    let restored = tokio::time::timeout(Duration::from_secs(10), history.recv());
    let restored = restored.await.unwrap().unwrap();
    let mut lines: Vec<String> = restored.iter().filter_map(|e| line(&e.event)).collect();
    let image = lines.remove(4);
    assert!(image.contains("paseo-attachments/image.png"), "{image}");
    assert_eq!(
        lines,
        [
            "+1-Reader running parent=- call=old title=review · m (p)",
            "1-Reader: user_message read",
            "1-Reader: assistant_message cannot",
            "1-Reader: read x completed",
            "+1-Reader failed parent=- call=old title=review · m (p)",
            "+../../gone running parent=- call=old title=review",
            "+../../gone canceled parent=- call=old title=review",
        ]
    );

    let ran = [
        "<Scout> call running",
        "<Scout> call running",
        "+0-Scout running parent=- call=call title=explore",
        "+0-Scout running parent=- call=call title=explore · m (p)",
        "0-Scout: user_message look",
        "0-Scout: assistant_message ok",
        "0-Scout: bash c1 running",
        "0-Scout: bash c1 completed",
    ];
    let lines = turn(&mut session, "go").await;
    assert_eq!(lines[..ran.len()], ran);
    assert_eq!(
        lines[ran.len()..],
        [
            "+0-Scout completed parent=- call=call title=explore · m (p)",
            "<Scout> call completed",
        ]
    );
    let prompt = ClaudePromptInput::Text("fail".to_owned());
    session.send_prompt(prompt).await.unwrap();
    let mut last = String::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
        match event.await.unwrap().unwrap() {
            AgentStreamEvent::TurnFailed { .. } => break,
            event => last = line(&event).unwrap_or(last),
        }
    }
    assert!(last.starts_with("+0-Scout canceled"), "{last}");
    session.close().await.unwrap();
}

const OPENCODE: &str = r#"#!/usr/bin/env python3
import json, os, queue, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if "--version" in sys.argv:
    print("1.2.3")
    sys.exit()

streams, steered = [], threading.Event()
def emit(type, session, **more):
    for stream in list(streams):
        stream.put({"type": type, "properties": {"sessionID": session, **more}})
def text(id, message, words, session):
    return {"id": id, "messageID": message, "sessionID": session, "type": "text", "text": words, "time": {"start": 1, "end": 2}}
def reply(id, **more):
    return {"id": id, "role": "assistant", "agent": "explore", "modelID": "m", "variant": "high", "time": {"created": 1, "completed": 2},
            "tokens": {"input": 1000, "output": 200, "reasoning": 0, "cache": {"read": 34, "write": 0}}, **more}
def task(status, session="ses_1", **more):
    return {"id": "p_task", "messageID": "m_root", "sessionID": session, "type": "tool", "tool": "task", "callID": "call",
            "state": {"status": status, "input": {"subagent_type": "explore", "description": "Find it"}, **more}}
def info(id, parent):
    return {"id": id, "parentID": parent, "title": "Title of " + id, "directory": "/w/" + id, "time": {"created": 1700000000000}}

def work():
    # Another client works with the same server.
    emit("session.status", "ses_other", status={"type": "busy"})
    emit("permission.asked", "ses_other", id="theirs", permission="bash")
    emit("message.part.updated", "ses_1", part=task("running"))
    emit("session.created", "ses_kid", info=info("ses_kid", "ses_1"))
    emit("session.status", "ses_kid", status={"type": "busy"})
    emit("message.updated", "ses_kid", info={"id": "u", "role": "user"})
    emit("message.part.updated", "ses_kid", part=text("p_u", "u", "look", "ses_kid"))
    emit("message.part.delta", "ses_kid", messageID="a", partID="p_a", field="text", delta="fou")
    emit("message.part.updated", "ses_kid", part=text("p_a", "a", "found", "ses_kid"))
    emit("message.updated", "ses_kid", info=reply("a"))
    emit("session.created", "ses_deep", info=info("ses_deep", "ses_kid"))
    emit("session.error", "ses_deep", error={"name": "ProviderError"})
    emit("session.idle", "ses_deep")
    emit("question.asked", "ses_kid", id="que", tool={"messageID": "a", "callID": "c"}, questions=[
        {"question": "Which?", "header": "Parts", "multiple": True, "options": [{"label": "a, b", "description": "Both"}, {"label": "c", "description": ""}]},
        {"question": "Why?", "header": "Reason", "options": []}])

def finish():
    emit("session.idle", "ses_kid")
    emit("message.part.updated", "ses_1", part=task("completed", metadata={"sessionId": "ses_kid"}, output="found"))
    steered.wait()
    emit("session.idle", "ses_1")

stored = {
    "ses_1": [{"info": reply("m_root"), "parts": [task("completed", output="task_id: ses_kid (for resuming)\nfound")]}],
    "ses_kid": [{"info": {"id": "u", "role": "user", "time": {"created": 1}}, "parts": [text("p_u", "u", "look", "ses_kid")]},
                {"info": reply("a"), "parts": [text("p_a", "a", "found", "ses_kid")]}],
    "ses_deep": [{"info": reply("d", error={"name": "MessageAbortedError"}), "parts": []}],
}
children = {"ses_1": [info("ses_kid", "ses_1")], "ses_kid": [info("ses_deep", "ses_kid")]}

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def answer(self, value, status=200):
        reply = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)
    def do_GET(self):
        path = self.path.split("?")[0]
        parts = path.split("/")[1:]
        if path == "/global/event":
            events = queue.Queue()
            streams.append(events)
            self.send_response(200)
            self.end_headers()
            while True:
                self.wfile.write(("data: " + json.dumps(events.get()) + "\n\n").encode())
                self.wfile.flush()
        if parts[-1] == "message":
            return self.answer(stored[parts[1]])
        if parts[-1] == "children":
            return self.answer(children.get(parts[1], []))
        self.answer({"id": parts[1]} if parts[0] == "session" and parts[1:] != ["status"] else {})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"null")
        path = self.path.split("?")[0]
        words = json.dumps(body)
        with open("requests.jsonl", "a") as log:
            log.write(json.dumps([path, body]) + "\n")
        if "too late" in words:
            return self.answer({"message": "Session not found"}, 404)
        self.answer({"id": "ses_1"})
        if "go on" in words:
            steered.set()
        elif path.endswith("/prompt_async"):
            work()
        elif "/question/" in path:
            emit("permission.asked", "ses_kid", id="req", permission="bash")
        elif "permissions" in path:
            threading.Thread(target=finish, daemon=True).start()

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#;

#[tokio::test]
async fn opencode_shows_and_restores_what_its_subagents_do() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fake-opencode");
    fs::write(&path, OPENCODE).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let start = spec(ProviderKind::OpenCode, "opencode", path, dir.path());
    let mut session = ProviderSession::start_non_claude(start.clone())
        .await
        .unwrap();
    assert!(session.take_child_history().is_none());
    let early = session.steer("go").await.unwrap_err();
    assert!(matches!(early, ClaudeError::CannotSteer { .. }));

    session
        .send_prompt(ClaudePromptInput::Text("work".to_owned()))
        .await
        .unwrap();
    let mut lines = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
        let event = event.await.unwrap_or_else(|_| panic!("stuck: {lines:#?}"));
        let event = event.unwrap();
        if let AgentStreamEvent::PermissionRequested { request, .. } = &event {
            let answers = json!({"Parts": "a, b, mine", "Reason": "this, that"});
            let is_question = request.id == "que";
            let allow = AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: is_question.then(|| [("answers".to_owned(), answers)].into()),
                updated_permissions: None,
            };
            session
                .respond_permission(&request.id, allow)
                .await
                .unwrap();
            if is_question {
                let asked = &request.input.as_ref().unwrap()["questions"];
                assert_eq!(
                    *asked,
                    json!([{"question": "Which?", "header": "Parts", "multiSelect": true, "allowOther": true,
                            "options": [{"label": "a, b", "description": "Both"}, {"label": "c"}]},
                        {"question": "Why?", "header": "Reason", "allowOther": true, "options": []}])
                );
                continue;
            }
            assert_eq!(request.id, "req");
            let late = session.steer("too late").await.unwrap_err();
            assert!(matches!(late, ClaudeError::CannotSteer { .. }), "{late}");
            session.steer("go on").await.unwrap();
        }
        match line(&event) {
            Some(line) if line == "end" => break,
            line => lines.extend(line),
        }
    }
    assert_eq!(
        lines,
        [
            "<explore> call running",
            "+ses_kid running parent=- call=- title=-",
            "+ses_kid running parent=- call=call title=explore",
            "<explore> call running",
            "ses_kid: user_message look",
            "ses_kid: assistant_message fou",
            "ses_kid: assistant_message nd",
            "+ses_kid running parent=- call=call title=explore",
            "+ses_deep running parent=ses_kid call=- title=-",
            "+ses_deep failed parent=ses_kid call=- title=-",
            "+ses_kid completed parent=- call=call title=explore",
            "<explore> call completed",
        ]
    );
    let log = fs::read_to_string(dir.path().join("requests.jsonl")).unwrap();
    assert!(log.contains("/session/ses_kid/permissions/req"), "{log}");
    let answers = r#"["/question/que/reply", {"answers": [["a, b", "mine"], ["this, that"]]}]"#;
    assert!(log.contains(answers), "{log}");
    session.close().await.unwrap();

    let mut again = start;
    again.resume_session_id = Some("ses_1".to_owned());
    let mut session = ProviderSession::start_non_claude(again).await.unwrap();
    let mut history = session.take_child_history().unwrap();
    let restored = tokio::time::timeout(Duration::from_secs(10), history.recv());
    let restored = restored.await.unwrap().unwrap();
    let lines: Vec<String> = restored.iter().filter_map(|e| line(&e.event)).collect();
    assert_eq!(
        lines,
        [
            "+ses_kid completed parent=- call=call title=explore",
            "ses_kid: user_message look",
            "ses_kid: assistant_message found",
            "+ses_deep canceled parent=ses_kid call=- title=explore",
        ]
    );
    let AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } = &restored[0].event else {
        panic!("{restored:?}");
    };
    assert_eq!(
        json!(subagent),
        json!({"id": "ses_kid", "title": "explore", "description": "Find it", "status": "completed",
            "toolCallId": "call", "subtitle": "explore · m · High · 1.2k tokens", "cwd": "/w/ses_kid"})
    );
    session.close().await.unwrap();
}
