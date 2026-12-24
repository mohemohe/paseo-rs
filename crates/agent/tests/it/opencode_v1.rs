//! Sessions of OpenCode 1 against a scripted server.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use paseo_agent::ClaudeError;
use paseo_agent::providers::{ProviderKind, ProviderLaunchSpec, ProviderSession};
use paseo_protocol::{
    AgentPermissionRequest, AgentPermissionResponse, AgentStreamEvent, AgentTimelineItem,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const SERVER: &str = r#"#!/usr/bin/env python3
import json, queue, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
if "--version" in sys.argv:
    print("1.4.0")
    sys.exit()

streams = []
stored = []
rules = [{"permission": "edit", "pattern": "*", "action": "allow", "id": "r"}] if "--ruled" in sys.argv else []
waiting = []

def emit(kind, session="ses_1", **props):
    for events in list(streams):
        events.put({"directory": "/w", "payload": {"type": kind, "properties": {"sessionID": session, **props}}})
def message(id, role, *parts, **info):
    own = {"id": id, "role": role, "sessionID": "ses_1", **info}
    return {"info": own, "parts": [{"sessionID": "ses_1", "messageID": id, **part} for part in parts]}
def text(id, value):
    return {"id": id, "type": "text", "text": value, "time": {"start": 1, "end": 2}}
def show(row):
    emit("message.updated", info=row["info"])
    for part in row["parts"]:
        emit("message.part.updated", part=part)

def prompt(id, words):
    if "ask" in words:
        emit("permission.asked", id="per_1", permission="docs_read page", patterns=["a", "b"], metadata={"reason": "Look"})
        emit("permission.asked", id="per_2", permission="bash", metadata={"input": {"command": "ls", "cwd": "/w"}})
    elif "typed" in words:
        for _ in range(2):
            show(message("m7", "assistant", structured={"ok": True}, time={"created": 1, "completed": 2}))
        emit("session.idle")
    elif "later" in words:
        show(message(id, "user", text("u", words)))
        emit("session.idle")
        # Another client prompts the session.
        show(message("m8", "user", {**text("n", "Injected"), "synthetic": True}, text("o", "From the terminal")))
        emit("session.status", status={"type": "busy"})
        show(message("m9", "assistant", text("l", "Done later")))
        emit("session.error", error={"name": "MessageAbortedError"})
        emit("session.idle")
    elif "gap" in words:
        kid = {"id": "ses_2", "parentID": "ses_1", "directory": "/elsewhere"}
        emit("session.created", "ses_2", info=kid)
        emit("permission.asked", id="lost", permission="edit")
        time.sleep(0.2)
        waiting.append({"id": "new", "sessionID": "ses_1", "permission": "read"})
        waiting.append({"id": "kid", "sessionID": "ses_2", "permission": "read"})
        stored.extend([message(id, "user", text("u", words)), message("m2", "assistant", text("a", "Made it"))])
        for events in list(streams):
            events.put(None)
        streams.clear()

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
        if path == "/global/event":
            events = queue.Queue()
            streams.append(events)
            self.send_response(200)
            self.end_headers()
            while (event := events.get()) is not None:
                self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
                self.wfile.flush()
        elif path == "/command":
            self.answer([{"name": "review", "description": "Review it", "hints": ["$1", "$2"]},
                         {"name": "pdf", "source": "skill"}])
        elif path == "/session/ses_1":
            self.answer({"id": "ses_1", "permission": rules})
        elif path == "/agent":
            self.answer([{"name": name, "permission": [{"permission": "edit", "pattern": "*", "action": action}]}
                         for name, action in (("build", "ask"), ("plan", "deny"))])
        elif path == "/permission":
            other = "elsewhere" in self.path
            self.answer([row for row in waiting if (row["id"] == "kid") == other])
        elif path == "/session/ses_1/children":
            self.answer([{"id": "ses_2", "parentID": "ses_1", "directory": "/elsewhere"}] if waiting else [])
        elif path == "/session/ses_2/children":
            self.answer([])
        elif path == "/session/status":
            self.answer({})
        elif path == "/session/ses_2/message":
            self.answer([message("k1", "assistant", {**text("k", "Found it"), "sessionID": "ses_2"}, sessionID="ses_2", error={"name": "ProviderError"})])
        elif path == "/question":
            self.answer([])
        elif path == "/session/ses_1/message":
            self.answer(stored)
        else:
            self.answer({})
    def do_PATCH(self):
        rules.extend(self.read()[1]["permission"])
        self.answer({})
    def read(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"null")
        path = self.path.split("?")[0]
        with open("requests.jsonl", "a") as log:
            log.write(json.dumps([path, body, self.path]) + "\n")
        return path, body
    def do_POST(self):
        path, body = self.read()
        if path.endswith("/command"):
            if body["arguments"] == "fail":
                return self.answer({"message": "No such file"}, 500)
            show(message("m3", "assistant", text("c", "Reviewed " + body["arguments"])))
            emit("session.idle")
        if path.endswith("/summarize"):
            show(message("m4", "user", {"id": "k", "type": "compaction", "auto": False}))
            show(message("m5", "assistant", text("s", "A summary")))
            emit("session.compacted")
            emit("session.idle")
        self.answer({"id": "ses_1"})
        if path.endswith("/prompt_async"):
            prompt(body["messageID"], json.dumps(body["parts"]))
        elif path.endswith("/permissions/per_2"):
            emit("permission.replied", requestID="per_2", reply=body["response"])
            emit("session.idle")

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#;

fn spec(dir: &TempDir) -> ProviderLaunchSpec {
    let path = dir.path().join("fake-opencode");
    fs::write(&path, SERVER).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    ProviderLaunchSpec {
        provider_id: "opencode".to_owned(),
        label: "Test".to_owned(),
        kind: ProviderKind::OpenCode,
        executable: path,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: dir.path().to_path_buf(),
        model: Some("acme/large".to_owned()),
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

fn requests(dir: &Path, path: &str) -> Vec<Value> {
    let log = fs::read_to_string(dir.join("requests.jsonl")).unwrap();
    let rows = log.lines().map(|row| serde_json::from_str(row).unwrap());
    let rows = rows.filter(|row: &Value| row[0] == path);
    rows.map(|mut row| row[1].take()).collect()
}

async fn next(session: &mut ProviderSession) -> AgentStreamEvent {
    let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
    event.await.expect("an event").expect("a running session")
}

async fn requested(session: &mut ProviderSession) -> AgentPermissionRequest {
    loop {
        if let AgentStreamEvent::PermissionRequested { request, .. } = next(session).await {
            return *request;
        }
    }
}

/// What a turn shows until its end.
async fn turn(session: &mut ProviderSession, prompt: &str) -> Vec<String> {
    session.send_prompt(prompt.into()).await.unwrap();
    turn_rest(session).await
}

async fn turn_rest(session: &mut ProviderSession) -> Vec<String> {
    let mut shown = Vec::new();
    loop {
        match next(session).await {
            AgentStreamEvent::Timeline { item, .. } => shown.push(match *item {
                AgentTimelineItem::AssistantMessage { text, .. } => text,
                item => {
                    let item = json!(item);
                    format!("{} {} {}", item["type"], item["status"], item["trigger"])
                }
            }),
            AgentStreamEvent::PermissionRequested { request, .. } => {
                shown.push(format!("? {}", request.id));
            }
            AgentStreamEvent::PermissionResolved { request_id, .. } => {
                shown.push(format!("! {request_id}"));
            }
            AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                shown.push(format!("{} {:?}", subagent.id, subagent.status));
            }
            AgentStreamEvent::ProviderSubagentTimeline {
                item: AgentTimelineItem::AssistantMessage { text, .. },
                ..
            } => shown.push(format!("> {text}")),
            AgentStreamEvent::TurnCompleted { .. } => return shown,
            AgentStreamEvent::TurnFailed { error, .. } => {
                shown.push(error);
                return shown;
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn permissions_say_what_they_are_for_and_can_be_allowed_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let mut start = spec(&dir);
    start.provider_options =
        BTreeMap::from([("permission".to_owned(), json!({"bash": {"ls *": "allow"}}))]);
    start.tool_policy = Some(
        json!({"preapproved": [{"kind": "mcp", "server": "docs", "tool": "find"}],
            "unmatched": "deny"}),
    );
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    let created = &requests(dir.path(), "/session")[0]["permission"];
    let rules = json!([
        {"permission": "bash", "pattern": "ls *", "action": "allow"},
        {"permission": "docs_find", "pattern": "*", "action": "allow"},
        {"permission": "question", "pattern": "*", "action": "deny"},
    ]);
    assert_eq!(*created, rules);

    session.send_prompt("ask".into()).await.unwrap();
    let docs = requested(&mut session).await;
    assert_eq!(docs.title.as_deref(), Some("Docs Read Page"));
    assert_eq!(docs.description.as_deref(), Some("Look - Scope: a, b"));
    let shell = requested(&mut session).await;
    assert_eq!(shell.title.as_deref(), Some("Run shell command"));
    let detail = json!({"type": "shell", "command": "ls", "cwd": "/w"});
    assert_eq!(json!(shell.detail), detail);
    let always = &shell.actions.as_ref().unwrap()[1];
    assert_eq!(always.label, "Allow always");
    let allow = AgentPermissionResponse::Allow {
        selected_action_id: Some(always.id.clone()),
        updated_input: None,
        updated_permissions: None,
    };
    session.respond_permission("per_2", allow).await.unwrap();
    let answers = requests(dir.path(), "/session/ses_1/permissions/per_2");
    assert_eq!(answers, [json!({"response": "always"})]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_session_keeps_no_rules_that_were_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut start = spec(&dir);
    start.args.push("--ruled".to_owned());
    start.resume_session_id = Some("ses_1".to_owned());
    start.mode_id = Some("full-access".to_owned());
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    session.set_mode("build").await.unwrap();
    session.set_mode("plan").await.unwrap();
    let edit = |action: &str| json!({"permission": [{"permission": "edit", "pattern": "*", "action": action}]});
    assert_eq!(
        requests(dir.path(), "/session/ses_1"),
        [edit("ask"), edit("deny")]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn auto_accept_allows_tools_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(&dir)).await.unwrap();
    let controls = json!(session.option_controls());
    assert_eq!(controls[0]["key"], "auto_accept");
    let on = BTreeMap::from([("auto_accept".to_owned(), json!(true))]);
    session.apply_options(&on).await.unwrap();
    assert!(turn(&mut session, "ask").await.is_empty());
    for id in ["per_1", "per_2"] {
        let path = format!("/session/ses_1/permissions/{id}");
        assert_eq!(requests(dir.path(), &path), [json!({"response": "once"})]);
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_lost_stream_opens_again_and_the_gap_is_filled() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(&dir)).await.unwrap();
    assert_eq!(
        turn(&mut session, "gap").await,
        [
            "ses_2 Running",
            "? lost",
            "> Found it",
            "ses_2 Failed",
            "! lost",
            "? kid",
            "? new",
            "Made it"
        ]
    );
    // The subagent works in another directory, and takes the answer there.
    let allow = AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: None,
        updated_permissions: None,
    };
    session.respond_permission("kid", allow).await.unwrap();
    let log = fs::read_to_string(dir.path().join("requests.jsonl")).unwrap();
    assert!(log.contains("/session/ses_2/permissions/kid?directory=%2Felsewhere"));
    // The new stream goes on.
    assert_eq!(turn(&mut session, "/review x").await, ["Reviewed x"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_turn_that_opencode_starts_itself_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(&dir)).await.unwrap();
    assert!(turn(&mut session, "later").await.is_empty());
    let AgentStreamEvent::Timeline { item, .. } = next(&mut session).await else {
        panic!("the prompt shows");
    };
    assert!(json!(item).to_string().contains("From the terminal"));
    let AgentStreamEvent::TurnStarted { turn_id, .. } = next(&mut session).await else {
        panic!("then the turn starts");
    };
    assert!(turn_id.is_some());
    let AgentStreamEvent::Timeline { item, .. } = next(&mut session).await else {
        panic!("the turn shows its reply");
    };
    assert!(json!(item).to_string().contains("Done later"));
    let ended = next(&mut session).await;
    assert!(
        matches!(&ended, AgentStreamEvent::TurnCanceled { turn_id: ended, .. } if *ended == turn_id),
        "{ended:?}"
    );
    // The end of the run says nothing more.
    assert_eq!(turn(&mut session, "/review x").await, ["Reviewed x"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn an_answer_can_follow_a_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(&dir)).await.unwrap();
    let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}});
    session
        .send_structured_prompt("typed".into(), &schema)
        .await
        .unwrap();
    assert_eq!(turn_rest(&mut session).await, [r#"{"ok":true}"#]);
    assert!(turn(&mut session, "typed").await.is_empty());
    let sent = requests(dir.path(), "/session/ses_1/prompt_async");
    assert_eq!(
        sent[0]["format"],
        json!({"type": "json_schema", "schema": schema})
    );
    assert!(sent[1].get("format").is_none());
    session.close().await.unwrap();
}

#[tokio::test]
async fn commands_run_and_compactions_show_without_their_summary() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(&dir)).await.unwrap();
    let commands = json!(session.list_commands());
    let names = commands.as_array().unwrap().iter();
    let names: Vec<_> = names.map(|command| &command["name"]).collect();
    assert_eq!(names, ["compact", "summarize", "review", "pdf"]);
    assert_eq!(commands[2]["argumentHint"], "$1 $2");
    assert_eq!(commands[3]["kind"], "skill");

    session.send_prompt("wait".into()).await.unwrap();
    let steered = session.steer("/review a b").await;
    assert!(matches!(steered, Err(ClaudeError::CannotSteer { .. })));
    session.steer("more").await.unwrap();
    assert_eq!(turn(&mut session, "/review a b").await, ["Reviewed a b"]);
    let sent = &requests(dir.path(), "/session/ses_1/command")[0];
    assert_eq!(sent["command"], "review");
    assert_eq!(sent["model"], "acme/large");
    let failed = turn(&mut session, "/review fail").await;
    assert!(failed[0].contains("No such file"), "{failed:?}");
    assert_eq!(
        turn(&mut session, "/compact").await,
        [
            r#""compaction" "loading" "manual""#,
            r#""compaction" "completed" null"#
        ]
    );
    let sent = requests(dir.path(), "/session/ses_1/summarize");
    assert_eq!(sent, [json!({"providerID": "acme", "modelID": "large"})]);
    session.close().await.unwrap();
}
