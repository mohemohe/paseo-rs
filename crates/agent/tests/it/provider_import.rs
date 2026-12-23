//! Listing and reading sessions other providers keep, through fake CLIs and session files.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use paseo_agent::providers::{
    ImportListOptions, ProviderOverrideInput, ResolvedProviderConfig, list_importable_sessions,
    read_importable_session, resolve_provider_registry,
};
use paseo_agent::{ProviderImageStore, SessionHistoryEntry};
use serde_json::{Value, json};

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/usr/bin/env python3\n{body}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn provider(id: &str, command: Option<PathBuf>, env: &[(&str, &Path)]) -> ResolvedProviderConfig {
    let input = ProviderOverrideInput {
        command: command.map(|path| vec![path.to_string_lossy().into_owned()]),
        env: Some(
            env.iter()
                .map(|(key, value)| ((*key).to_owned(), value.to_string_lossy().into_owned()))
                .collect(),
        ),
        enabled: Some(true),
        ..ProviderOverrideInput::default()
    };
    resolve_provider_registry(&BTreeMap::from([(id.to_owned(), input)]))
        .into_iter()
        .find(|provider| provider.id == id)
        .unwrap()
}

fn options(limit: usize, cwd: Option<&Path>) -> ImportListOptions {
    ImportListOptions {
        limit,
        scan_limit: None,
        cwd: cwd.map(|path| path.to_string_lossy().into_owned()),
    }
}

/// Stores images under `home`, all by the same name.
fn image_store(home: &Path) -> ProviderImageStore {
    use std::os::unix::fs::MetadataExt;
    ProviderImageStore::new(home, home.metadata().unwrap().uid(), |reader| {
        std::io::copy(reader, &mut std::io::sink())?;
        Ok("image".to_owned())
    })
}

/// Each row as `(kind, text or status, timestamp)`.
fn rows(history: &[SessionHistoryEntry]) -> Vec<(String, String, Option<String>)> {
    history
        .iter()
        .map(|entry| {
            let item = json!(entry.item);
            let text = item["text"].as_str().or_else(|| item["status"].as_str());
            (
                item["type"].as_str().unwrap().to_owned(),
                text.unwrap_or_default().to_owned(),
                entry.timestamp.clone(),
            )
        })
        .collect()
}

fn row(kind: &str, text: &str, time: Option<&str>) -> (String, String, Option<String>) {
    (kind.into(), text.into(), time.map(str::to_owned))
}

const RPC: &str = r#"
import json, os, sys
def send(value):
    print(json.dumps(value), flush=True)
def answer(message, result):
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})
"#;

#[tokio::test]
async fn codex_threads_are_paged_filtered_and_read_in_both_history_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "codex",
        &format!(
            r#"{RPC}
cwd = os.environ["PROJECT"]
def thread(id, where, **extra):
    return {{"id": id, "cwd": where, "preview": "Fix\n the parser", "createdAt": 1, "updatedAt": 1735689600, **extra}}
items = [
    {{"type": "userMessage", "id": "u1", "content": [{{"type": "text", "text": "Fix"}}, {{"type": "image", "url": "x"}}, {{"type": "text", "text": "it"}}]}},
    {{"type": "reasoning", "id": "r1", "summary": [], "content": ["Hmm"]}},
    {{"type": "commandExecution", "id": "c1", "command": "ls", "aggregatedOutput": "a", "exitCode": 0, "status": "completed"}},
    {{"type": "mcpToolCall", "id": "s1", "tool": "shot", "status": "completed", "result": {{"content": [{{"type": "image", "data": "aGk=", "mimeType": "image/png"}}]}}}},
    {{"type": "imageView", "id": "v1", "path": "/tmp/seen.png"}},
    {{"type": "agentMessage", "id": "a1", "text": "Done"}},
]
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {{}})
    if method == "initialize":
        answer(message, {{}})
    elif method == "thread/list":
        assert params["sortKey"] == "updated_at"
        if "cursor" not in params:
            answer(message, {{"data": [thread("one", cwd, name="Parser"), thread("other", "/elsewhere")], "nextCursor": "more"}})
        else:
            answer(message, {{"data": [thread("one", cwd), thread("two", cwd)], "nextCursor": None}})
    elif method == "thread/read":
        paged = params["threadId"] == "paged"
        assert not (paged and params["includeTurns"])
        result = thread(params["threadId"], cwd, name="Parser", model="gpt-x", reasoningEffort="high", historyMode="paginated" if paged else "legacy")
        if params["includeTurns"]:
            result["turns"] = [{{"id": "t", "startedAt": 1735689600, "completedAt": 1735689660, "items": items}}]
        answer(message, {{"thread": result}})
    elif method == "thread/resume":
        assert params == {{"threadId": params["threadId"], "excludeTurns": True}}
        settings = {{}} if params["threadId"] == "legacy" else {{"model": "gpt-y", "reasoningEffort": "low", "collaborationMode": {{"mode": "plan", "settings": {{"model": "gpt-y"}}}}}}
        answer(message, {{"thread": {{"id": params["threadId"]}}, **settings}})
    elif method == "thread/items/list":
        start = int(params.get("cursor", 0))
        page = [{{"turnId": "t", "item": item, "startedAtMs": 1735689600000}} for item in items[start:start + 2]]
        answer(message, {{"data": page, "nextCursor": str(start + 2) if start + 2 < len(items) else None}})
"#
        ),
    );
    let provider = provider("codex", Some(command), &[("PROJECT", &cwd)]);
    let listed = list_importable_sessions(&provider, &options(20, Some(&cwd)))
        .await
        .unwrap();
    let handles: Vec<_> = listed.iter().map(|s| s.handle.as_str()).collect();
    assert_eq!(handles, ["one", "two"]);
    assert_eq!(listed[0].title.as_deref(), Some("Parser"));
    assert_eq!(listed[1].title.as_deref(), Some("Fix\n the parser"));
    assert_eq!(
        listed[0].first_prompt_preview.as_deref(),
        Some("Fix the parser")
    );
    let day = "2025-01-01T00:00:00.000Z";
    assert_eq!(listed[0].last_activity_at.as_deref(), Some(day));

    for (handle, reply_time) in [("legacy", "2025-01-01T00:01:00.000Z"), ("paged", day)] {
        let images = image_store(&cwd);
        let read = read_importable_session(&provider, handle, &cwd, Some(&images))
            .await
            .unwrap();
        assert_eq!(read.session_id, handle);
        assert_eq!(read.title.as_deref(), Some("Parser"));
        let (model, effort, options) = match handle {
            "legacy" => ("gpt-x", "high", json!({})),
            _ => ("gpt-y", "low", json!({"plan_mode":true})),
        };
        assert_eq!(read.model.as_deref(), Some(model));
        assert_eq!(read.thinking_option_id.as_deref(), Some(effort));
        assert_eq!(json!(read.provider_options), options);
        assert_eq!(json!(read.history[0].item)["messageId"], "u1");
        let shot = cwd.join("paseo-attachments/image.png");
        assert_eq!(fs::read(&shot).unwrap(), b"hi");
        let shot = format!("\n\n![Image](file://{})\n\n", shot.display());
        let seen = "\n\n![Image](file:///tmp/seen.png)\n\n";
        assert_eq!(
            rows(&read.history),
            [
                row("user_message", "Fix\nit", Some(day)),
                row("reasoning", "Hmm", Some(reply_time)),
                row("tool_call", "completed", Some(reply_time)),
                row("tool_call", "completed", Some(reply_time)),
                row("assistant_message", &shot, Some(reply_time)),
                row("assistant_message", seen, Some(reply_time)),
                row("assistant_message", "Done", Some(reply_time)),
            ]
        );
        let call = json!(read.history[3].item);
        assert_eq!(call["detail"]["output"]["content"][0]["text"], "[image]");
    }
}

#[tokio::test]
async fn acp_sessions_come_from_session_list_and_the_replayed_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "copilot",
        &format!(
            r#"{RPC}
cwd = os.environ["PROJECT"]
def update(id, kind, **fields):
    send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": id, "update": {{"sessionUpdate": kind, **fields}}}}}})
def text(value):
    return {{"type": "text", "text": value}}
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {{}})
    if method == "initialize":
        answer(message, {{"protocolVersion": 1, "agentCapabilities": {{"loadSession": True, "sessionCapabilities": {{"list": {{}}}}}}}})
    elif method == "session/list":
        assert params == {{"cwd": cwd}}
        answer(message, {{"sessions": [
            {{"sessionId": "full", "cwd": cwd, "title": "Parser", "updatedAt": "2025-01-01T00:00:00Z"}},
            {{"sessionId": "empty", "cwd": cwd}},
            {{"sessionId": "broken", "cwd": cwd}}]}})
    elif method == "session/load":
        id = params["sessionId"]
        if id == "broken":
            send({{"jsonrpc": "2.0", "id": message["id"], "error": {{"code": 1, "message": "gone"}}}})
            continue
        if id == "full":
            update(id, "user_message_chunk", content=text("Fix "))
            update(id, "user_message_chunk", content=text("it"))
            update(id, "agent_thought_chunk", content=text("Hmm"))
            update(id, "tool_call", toolCallId="c", title="bash", rawInput={{"command": "ls"}}, status="pending")
            update(id, "tool_call_update", toolCallId="c", status="completed", rawOutput="a")
            update(id, "agent_message_chunk", content=text("Do"))
            update(id, "agent_message_chunk", content=text("ne"))
            update(id, "user_message_chunk", content=text("Thanks"))
            update(id, "tool_call", toolCallId="d", title="bash", rawInput={{}}, status="in_progress")
        answer(message, {{"modes": {{"currentModeId": "plan", "availableModes": []}}}})
"#
        ),
    );
    let provider = provider("copilot", Some(command), &[("PROJECT", &cwd)]);
    let listed = list_importable_sessions(&provider, &options(20, Some(&cwd)))
        .await
        .unwrap();
    let handles: Vec<_> = listed.iter().map(|s| s.handle.as_str()).collect();
    assert_eq!(handles, ["full", "broken"]);
    assert_eq!(listed[0].first_prompt_preview.as_deref(), Some("Fix it"));
    assert_eq!(listed[0].last_prompt_preview.as_deref(), Some("Thanks"));
    assert_eq!(
        listed[0].last_activity_at.as_deref(),
        Some("2025-01-01T00:00:00Z")
    );

    let read = read_importable_session(&provider, "full", &cwd, None)
        .await
        .unwrap();
    assert_eq!(
        rows(&read.history),
        [
            row("user_message", "Fix it", None),
            row("reasoning", "Hmm", None),
            row("tool_call", "completed", None),
            row("assistant_message", "Done", None),
            row("user_message", "Thanks", None),
            row("tool_call", "canceled", None),
        ]
    );
    assert_eq!(read.mode_id.as_deref(), Some("plan"));
    let call = json!(read.history[2].item);
    assert_eq!(call["name"], "bash");
    assert_eq!(call["detail"]["command"], "ls");
    assert_eq!(call["detail"]["output"], "a");
    let error = read_importable_session(&provider, "broken", &cwd, None)
        .await
        .unwrap_err();
    assert!(error.contains("gone"), "{error}");
}

#[tokio::test]
async fn muse_sessions_are_listed_by_page_and_read_through_a_resume() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "muse",
        &format!(
            r#"{RPC}
assert sys.argv[1:] == ["serve"], sys.argv
project = os.environ["PROJECT"]
def session(id, root):
    return {{"sessionId": id, "workspaceRoot": root, "title": "Title " + id, "updatedAt": "2026-09-29T17:50:22.071649Z", "modelId": None}}
def item(id, kind, **fields):
    return {{"itemId": id, "revision": 1, "kind": kind, "status": "completed", "recordedAt": "2026-09-29T17:50:22Z", **fields}}
items = [
    item("u", "userMessage", text="<system>Fix it", displayText="Fix it"),
    item("r", "reasoning", summary=["Hm", "m"]),
    item("t", "toolCall", tool="shell", args='{{"command": "ls"}}', callId="c", visibleOutput="a", status="inProgress"),
    item("n", "reminderChild"),
    item("s", "userShell", fallbackText="! pwd"),
    item("k", "subagent", status="inProgress", controlStatus="resultReady", role="scout", objective="Look", message="Found"),
    item("e", "toolCall", tool="edit_file", args='{{"path": "f", "find": "b", "replace": "c"}}', patchRef={{"id": "p"}}),
    item("a", "agentMessage", text="Done"),
]
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {{}})
    if method == "initialize":
        answer(message, {{}})
    elif method == "session/list":
        assert params["workspaceRoot"] == project, params
        if params["cursor"] is None:
            answer(message, {{"sessions": [session("one", project), session("loose", None)], "nextCursor": "next"}})
        else:
            answer(message, {{"sessions": [session("two", project), session("three", project)], "nextCursor": None}})
    elif method == "item/readOutput":
        assert params == {{"sessionId": "one", "itemId": "e", "outputRef": "p"}}, params
        patch = {{"files": [{{"path": "f", "hunks": [{{"oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-b", "+c"]}}]}}]}}
        answer(message, {{"content": json.dumps(patch), "encoding": "utf8", "eof": True}})
    elif method == "session/resume":
        if params["sessionId"] == "one":
            answer(message, {{"session": {{"sessionId": "one", "modelId": "meta/muse", "providerId": "meta", "approvalMode": {{"mode": "allowAll"}}}},
                "viewCursor": "v", "history": {{"mode": "inline", "items": items}}}})
        else:
            send({{"jsonrpc": "2.0", "id": message["id"], "error": {{"code": -32020, "message": "gone"}}}})
"#
        ),
    );
    let provider = provider("muse", Some(command), &[("PROJECT", &cwd)]);
    let listed = list_importable_sessions(&provider, &options(2, Some(&cwd)))
        .await
        .unwrap();
    let handles: Vec<_> = listed.iter().map(|s| s.handle.as_str()).collect();
    assert_eq!(handles, ["one", "two"]);
    assert_eq!(listed[0].title.as_deref(), Some("Title one"));
    assert_eq!(
        listed[0].last_activity_at.as_deref(),
        Some("2026-09-29T17:50:22.071649Z")
    );

    let read = read_importable_session(&provider, "one", &cwd, None)
        .await
        .unwrap();
    assert_eq!(read.model.as_deref(), Some("meta/muse"));
    assert_eq!(read.mode_id.as_deref(), Some("allowAll"));
    let at = Some("2026-09-29T17:50:22Z");
    assert_eq!(
        rows(&read.history),
        [
            row("user_message", "Fix it", at),
            row("reasoning", "Hm\nm", at),
            row("tool_call", "canceled", at),
            row("tool_call", "completed", at),
            row("tool_call", "completed", at),
            row("tool_call", "completed", at),
            row("assistant_message", "Done", at),
        ]
    );
    let detail = |index: usize| json!(read.history[index].item)["detail"].clone();
    assert_eq!(detail(3)["text"], "! pwd");
    assert_eq!(detail(4)["type"], "sub_agent");
    assert_eq!(detail(4)["description"], "Look");
    assert_eq!(
        detail(5)["unifiedDiff"],
        "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-b\n+c\n"
    );
    let error = read_importable_session(&provider, "lost", &cwd, None)
        .await
        .unwrap_err();
    assert!(error.contains("gone"), "{error}");
}

#[tokio::test]
async fn acp_session_without_replay_is_read_with_an_empty_history() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "copilot",
        &format!(
            r#"{RPC}
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {{}})
    if method == "initialize":
        answer(message, {{"protocolVersion": 1, "agentCapabilities": {{"sessionCapabilities": {{"list": {{}}, "resume": {{}}}}}}}})
    elif method == "session/resume":
        if params == {{"sessionId": "kept", "cwd": os.environ["PROJECT"], "mcpServers": []}}:
            answer(message, {{"configOptions": [{{"id": "m", "category": "mode", "currentValue": "plan"}}]}})
        else:
            send({{"jsonrpc": "2.0", "id": message["id"], "error": {{"code": 1, "message": "gone"}}}})
"#
        ),
    );
    let provider = provider("copilot", Some(command), &[("PROJECT", &cwd)]);
    let read = read_importable_session(&provider, "kept", &cwd, None)
        .await
        .unwrap();
    assert_eq!(read.native_handle, "kept");
    assert_eq!(read.mode_id.as_deref(), Some("plan"));
    assert!(read.history.is_empty());
    let error = read_importable_session(&provider, "lost", &cwd, None)
        .await
        .unwrap_err();
    assert!(error.contains("gone"), "{error}");
}

#[tokio::test]
async fn opencode_sessions_come_from_its_server_without_reverted_turns() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "opencode",
        r#"
import json, os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse
if "--version" in sys.argv:
    print("1.4.0")
    sys.exit()
cwd = os.environ["PROJECT"]
session = {"id": "ses", "directory": cwd, "title": "Parser", "agent": "plan", "time": {"created": 1, "updated": 1735689600000}, "revert": {"messageID": "m4"}}
def message(id, role, *parts, **info):
    return {"info": {"id": id, "role": role, "time": {"created": 1735689600000}, **info}, "parts": list(parts)}
messages = [
    message("m1", "user", {"type": "text", "text": "Fix it"}, {"type": "text", "text": "hidden", "synthetic": True}, model={"providerID": "acme", "modelID": "large"}),
    message("m2", "assistant", {"type": "step-start"}, {"type": "reasoning", "text": "Hmm"},
        {"type": "tool", "id": "p", "callID": "c", "tool": "bash", "state": {"status": "completed", "input": {"command": "ls"}, "output": "a", "time": {"start": 1735689660000}}},
        {"type": "tool", "id": "q", "callID": "d", "tool": "todowrite", "state": {"status": "completed",
            "input": {"todos": [{"content": "Parse", "status": "completed"}, {"content": "Print", "status": "in_progress"}]}}},
        {"type": "tool", "id": "r", "callID": "e", "tool": "read", "state": {"status": "completed", "input": {}, "output": "",
            "attachments": [{"mime": "image/png", "url": "data:image/png;base64,aGk="}, {"mime": "text/plain", "url": "data:text/plain,x"}]}},
        {"type": "text", "text": "Done"}),
    message("m2f", "user", {"type": "file", "mime": "image/png", "url": "data:image/png;base64,aGk="}),
    message("m3", "user", {"type": "compaction", "auto": True}),
    message("m3s", "assistant", {"type": "text", "text": "A summary"}),
    message("m4", "user", {"type": "text", "text": "Undone"}),
]
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        url = urlparse(self.path)
        query = parse_qs(url.query)
        body = None
        if url.path == "/experimental/session" and query["directory"] == [cwd] and query["roots"] == ["true"]:
            older = {**session, "id": "old", "title": " ", "time": {"created": 1000}}
            body = [older, {**session, "id": "x", "directory": "/elsewhere"}, session]
        elif url.path == "/session/ses":
            body = session
        elif url.path == "/session/ses/message":
            body = messages
        data = json.dumps(body).encode()
        self.send_response(200 if body is not None else 404)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
HTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#,
    );
    let provider = provider("opencode", Some(command), &[("PROJECT", &cwd)]);
    let listed = list_importable_sessions(&provider, &options(20, Some(&cwd)))
        .await
        .unwrap();
    let titles: Vec<_> = listed
        .iter()
        .map(|s| (s.handle.as_str(), s.title.as_deref()))
        .collect();
    assert_eq!(titles, [("ses", Some("Parser")), ("old", None)]);
    let day = "2025-01-01T00:00:00.000Z";
    assert_eq!(listed[0].last_activity_at.as_deref(), Some(day));

    let read = read_importable_session(&provider, "ses", &cwd, None)
        .await
        .unwrap();
    assert_eq!(read.model.as_deref(), Some("acme/large"));
    assert_eq!(read.mode_id.as_deref(), Some("plan"));
    let todos = json!(read.history[3].item);
    assert_eq!(todos["items"][0]["completed"], true, "{todos}");
    assert_eq!(todos["items"][1]["status"], "in_progress");
    // Without a store an image is only named.
    let omitted = "Image output was omitted because it was not available as a file path or URL.";
    assert_eq!(
        rows(&read.history),
        [
            row("user_message", "Fix it", Some(day)),
            row("reasoning", "Hmm", Some(day)),
            row("tool_call", "completed", Some("2025-01-01T00:01:00.000Z")),
            row("todo", "", Some(day)),
            row("tool_call", "completed", Some(day)),
            row("assistant_message", omitted, Some(day)),
            row("assistant_message", "Done", Some(day)),
            row("user_message", "", Some(day)),
            row("compaction", "completed", Some(day)),
        ]
    );
    let missing = read_importable_session(&provider, "nope", &cwd, None).await;
    assert!(missing.unwrap_err().contains("nope"));
}

fn write_session(path: &Path, rows: &[Value], modified: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    // A provider can be in the middle of its last record.
    fs::write(path, text + "{\"type\":\"mess").unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(modified))
        .unwrap();
}

fn message(id: &str, parent: &str, second: u32, body: Value) -> Value {
    json!({"type":"message","id":id,"parentId":parent,"message":body,
        "timestamp":format!("2025-01-01T00:00:{second:02}.000Z")})
}

#[tokio::test]
async fn pi_session_id_is_found_in_the_directory_the_project_configures() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap().join("project");
    fs::create_dir_all(cwd.join(".pi")).unwrap();
    fs::write(
        cwd.join(".pi/settings.json"),
        json!({"sessionDir":"./saved"}).to_string(),
    )
    .unwrap();
    write_session(
        &cwd.join("saved/2025_abc.jsonl"),
        &[
            json!({"type":"session","version":3,"id":"abc","cwd":cwd}),
            message("u", "", 1, json!({"role":"user","content":"Fix it"})),
        ],
        100,
    );
    let provider = provider("pi", None, &[("HOME", home.path())]);
    let read = read_importable_session(&provider, "abc", &cwd, None)
        .await
        .unwrap();
    assert_eq!(read.session_id, "abc");
    assert!(Path::new(&read.native_handle).is_absolute());
}

#[tokio::test]
async fn pi_files_replay_the_active_branch() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let sessions = home.path().join(".pi/agent/sessions");
    let file = sessions.join("--project--/2025-01-01T00-00-00_abc.jsonl");
    let session = |id: &str, cwd: &Path| json!({"type":"session","version":3,"id":id,"cwd":cwd});
    write_session(
        &file,
        &[
            session("abc", &cwd),
            json!({"type":"model_change","id":"m","parentId":null,"provider":"acme","modelId":"large"}),
            json!({"type":"thinking_level_change","id":"t","parentId":"m","thinkingLevel":"high"}),
            message("u1", "t", 1, json!({"role":"user","content":"Fix\n it"})),
            message(
                "dead",
                "u1",
                2,
                json!({"role":"assistant","content":[{"type":"text","text":"Abandoned"}]}),
            ),
            message(
                "a1",
                "u1",
                3,
                json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"Hmm"},
                {"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}},
                {"type":"toolCall","id":"c2","name":"bash","arguments":{"command":"rm"}}]}),
            ),
            message(
                "r1",
                "a1",
                4,
                json!({"role":"toolResult","toolCallId":"c1","toolName":"bash",
                "content":[{"type":"text","text":"a"}],"isError":false}),
            ),
            json!({"type":"session_info","id":"n","parentId":"r1","name":"Generated","autoTitle":true}),
            message(
                "u2",
                "n",
                5,
                json!({"role":"user","content":[{"type":"text","text":"Thanks"}]}),
            ),
        ],
        200,
    );
    write_session(
        &sessions.join("other/named.jsonl"),
        &[
            session("def", home.path()),
            json!({"type":"session_info","id":"n","parentId":null,"name":" Named "}),
        ],
        100,
    );
    fs::write(sessions.join("junk.jsonl"), "not json\n").unwrap();
    let provider = provider("pi", None, &[("HOME", home.path())]);
    let listed = list_importable_sessions(&provider, &options(20, None))
        .await
        .unwrap();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed[0].handle, file.to_string_lossy());
    assert_eq!(listed[0].title.as_deref(), Some("Fix\n it"));
    assert_eq!(listed[0].first_prompt_preview.as_deref(), Some("Fix it"));
    assert_eq!(listed[0].last_prompt_preview.as_deref(), Some("Thanks"));
    assert_eq!(
        listed[0].last_activity_at.as_deref(),
        Some("2025-01-01T00:00:05.000Z")
    );
    assert_eq!(listed[1].title.as_deref(), Some("Named"));
    assert_eq!(
        listed[1].last_activity_at.as_deref(),
        Some("1970-01-01T00:01:40.000Z")
    );
    let here = list_importable_sessions(&provider, &options(20, Some(&cwd)))
        .await
        .unwrap();
    assert_eq!(here, listed[..1]);

    // An id finds the same session as its file.
    for handle in [file.to_str().unwrap(), "abc"] {
        let read = read_importable_session(&provider, handle, &cwd, None)
            .await
            .unwrap();
        assert_eq!(read.session_id, "abc");
        assert_eq!(read.native_handle, file.to_string_lossy());
        assert_eq!(read.title, None);
        assert_eq!(read.model.as_deref(), Some("acme/large"));
        assert_eq!(read.thinking_option_id.as_deref(), Some("high"));
        let time = |second: u32| Some(format!("2025-01-01T00:00:{second:02}.000Z"));
        assert_eq!(
            rows(&read.history),
            [
                row("user_message", "Fix\n it", time(1).as_deref()),
                row("reasoning", "Hmm", time(3).as_deref()),
                row("tool_call", "running", time(3).as_deref()),
                row("tool_call", "running", time(3).as_deref()),
                row("tool_call", "completed", time(4).as_deref()),
                row("tool_call", "failed", time(5).as_deref()),
                row("user_message", "Thanks", time(5).as_deref()),
            ]
        );
        let user = json!(read.history[0].item);
        assert_eq!(user["messageId"], "u1");
        assert_eq!(json!(read.history[5].item)["error"], "Interrupted");
    }
}

#[tokio::test]
async fn omp_files_can_start_with_a_title_and_are_found_by_profile() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap();
    let sessions = home.path().join(".omp/profiles/work/agent/sessions");
    let rows_in = |title: Value, id: &str| {
        [
            title,
            json!({"type":"session","id":id,"cwd":cwd}),
            json!({"type":"model_change","id":"m","parentId":null,"model":"acme/large"}),
            message("u", "m", 1, json!({"role":"user","content":"Fix it"})),
            json!({"type":"compaction","id":"k","parentId":"u","tokensBefore":9}),
        ]
    };
    write_session(
        &sessions.join("2025-01-01T00-00-00_abc.jsonl"),
        &rows_in(json!({"type":"title","title":"Parser"}), "abc"),
        200,
    );
    write_session(
        &sessions.join("lexer-work.jsonl"),
        &rows_in(json!({"type":"custom","id":"c"}), "def"),
        100,
    );
    let provider = provider(
        "omp",
        None,
        &[("HOME", home.path()), ("OMP_PROFILE", Path::new("work"))],
    );
    let listed = list_importable_sessions(&provider, &options(20, Some(&cwd)))
        .await
        .unwrap();
    let titles: Vec<_> = listed.iter().map(|s| s.title.as_deref()).collect();
    assert_eq!(titles, [Some("Parser"), Some("lexer-work")]);
    let read = read_importable_session(&provider, "def", &cwd, None)
        .await
        .unwrap();
    assert_eq!(read.title, None);
    assert_eq!(read.model.as_deref(), Some("acme/large"));
    let kinds: Vec<_> = rows(&read.history).into_iter().map(|row| row.0).collect();
    assert_eq!(kinds, ["user_message", "compaction"]);
}

#[tokio::test]
async fn omp_replays_its_todos_images_and_turn_metrics() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().canonicalize().unwrap();
    let agent = cwd.join(".omp/profiles/work/agent");
    let hash = "a".repeat(64);
    fs::create_dir_all(agent.join("blobs")).unwrap();
    fs::write(agent.join("blobs").join(&hash), "hi").unwrap();
    let image = |data: String| json!({"type":"image","data":data,"mimeType":"image/png"});
    let result = |id: &str, name: &str, content: Value, details: Value| {
        json!({"role":"toolResult","toolCallId":id,"toolName":name,"content":content,
            "details":details,"isError":false})
    };
    let phases = json!({"phases":[{"name":"Build","tasks":[
        {"content":"Parse","status":"completed"},
        {"content":"Print","status":"blocked","blocker":"paper"},
        {"content":"Sing","status":"abandoned"}]}]});
    write_session(
        &agent.join("sessions/2025_abc.jsonl"),
        &[
            json!({"type":"session","id":"abc","cwd":cwd}),
            message(
                "u",
                "",
                1,
                json!({"role":"user","content":"Fix it","timestamp":1000}),
            ),
            message("t", "u", 2, result("c1", "todo", json!([]), phases)),
            message(
                "i",
                "t",
                3,
                result(
                    "c2",
                    "read",
                    json!([
                        image(format!("blob:sha256:{hash}")),
                        image(format!("blob:sha256:{}", "b".repeat(64)))
                    ]),
                    Value::Null,
                ),
            ),
            message(
                "a",
                "i",
                4,
                json!({"role":"assistant","stopReason":"stop","model":"large","timestamp":1000,
                    "duration":1500,"content":[{"type":"text","text":"Done"}]}),
            ),
        ],
        100,
    );
    let mut provider = provider(
        "omp",
        None,
        &[
            ("HOME", home.path()),
            ("OMP_PROFILE", Path::new("other")),
            ("XDG_DATA_HOME", Path::new("")),
        ],
    );
    // The command's own profile wins.
    provider.command.push("--profile=work".into());
    let images = image_store(&cwd);
    let read = read_importable_session(&provider, "abc", &cwd, Some(&images))
        .await
        .unwrap();
    let kinds: Vec<_> = rows(&read.history).into_iter().map(|row| row.0).collect();
    assert_eq!(
        kinds,
        [
            "user_message",
            "tool_call",
            "tool_call",
            "assistant_message",
            "assistant_message",
            "assistant_message",
            "todo"
        ]
    );
    let text = |index: usize| json!(read.history[index].item)["text"].to_string();
    assert!(
        text(3).contains("paseo-attachments/image.png"),
        "{}",
        text(3)
    );
    assert!(text(4).contains("omitted"), "{}", text(4));
    let metrics = json!(read.history[5].turn_metrics);
    assert_eq!(metrics[0], json!({"label":"Model","value":"large"}));
    assert_eq!(metrics[1], json!({"label":"Elapsed","value":"1.5s"}));
    assert!(read.history[6].turn_metrics.is_empty());
    let todo = &read.history[6];
    assert_eq!(todo.timestamp, read.history[5].timestamp);
    let items = json!(todo.item)["items"].clone();
    assert_eq!(items.as_array().unwrap().len(), 2, "{items}");
    assert_eq!(items[1]["text"], "Print (blocked: paper)");

    // OMP takes the variables its launch left empty from `.env` files.
    let data = cwd.join("data/omp/profiles/work");
    fs::create_dir_all(&data).unwrap();
    fs::rename(agent.join("blobs"), data.join("blobs")).unwrap();
    let env = format!(
        "# paths\nexport XDG_DATA_HOME='{}'\n",
        cwd.join("data").display()
    );
    fs::write(cwd.join(".env"), env).unwrap();
    let handle = agent.join("sessions/2025_abc.jsonl");
    let read = read_importable_session(&provider, handle.to_str().unwrap(), &cwd, Some(&images))
        .await
        .unwrap();
    let text = json!(read.history[3].item)["text"].to_string();
    assert!(text.contains("paseo-attachments/image.png"), "{text}");
}

#[tokio::test]
async fn a_derived_codex_lists_and_resumes_the_threads_of_its_own_model_provider() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let command = script(
        &cwd,
        "codex",
        &format!(
            r#"{RPC}
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {{}})
    if method == "initialize":
        answer(message, {{}})
    elif method == "thread/list":
        ids = sorted(params["modelProviders"])
        answer(message, {{"data": [{{"id": id, "cwd": os.environ["PROJECT"]}} for id in ids]}})
    elif method == "thread/read":
        answer(message, {{"thread": {{"id": params["threadId"], "modelProvider": params["threadId"], "turns": []}}}})
    elif method == "thread/resume":
        answer(message, {{"model": json.dumps([params["modelProvider"], params["config"]], sort_keys=True)}})
"#
        ),
    );
    let input = ProviderOverrideInput {
        extends: Some("codex".into()),
        label: Some("Work".into()),
        command: Some(vec![command.to_string_lossy().into_owned()]),
        env: Some(BTreeMap::from([
            ("PROJECT".into(), cwd.to_string_lossy().into_owned()),
            ("OPENAI_BASE_URL".into(), "https://acme.example/".into()),
            ("OPENAI_API_KEY".into(), "key".into()),
        ])),
        ..ProviderOverrideInput::default()
    };
    let provider = resolve_provider_registry(&BTreeMap::from([("work".to_owned(), input)]))
        .into_iter()
        .find(|provider| provider.id == "work")
        .unwrap();
    let listed = list_importable_sessions(&provider, &options(20, None))
        .await
        .unwrap();
    let handles: Vec<_> = listed.iter().map(|s| s.handle.as_str()).collect();
    assert_eq!(handles, ["paseo:work", "work"]);
    let config = json!({"name":"Work","base_url":"https://acme.example/v1","wire_api":"responses",
        "env_key":"OPENAI_API_KEY","requires_openai_auth":false});
    for (thread, selected) in [("work", "work"), ("openai", "paseo:work")] {
        let read = read_importable_session(&provider, thread, &cwd, None)
            .await
            .unwrap();
        let sent: Value = serde_json::from_str(&read.model.unwrap()).unwrap();
        assert_eq!(
            sent,
            json!([selected, {"model_provider":selected,
                "model_providers":{"paseo:work":config,"work":config}}])
        );
    }
}
