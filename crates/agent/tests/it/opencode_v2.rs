//! OpenCode 2 sessions against a server that speaks its API.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_agent::providers::{
    ImportListOptions, ProviderKind, ProviderLaunchSpec, ProviderOverrideInput, ProviderSession,
    ResolvedProviderConfig, discover_provider_catalog, list_importable_sessions,
    read_importable_session, resolve_provider_registry,
};
use paseo_agent::{ClaudeError, ClaudePromptInput, ClaudeRewindOutcome};
use paseo_protocol::{
    AgentPermissionRequest, AgentPermissionResponse, AgentRewindMode, AgentStreamEvent,
    AgentTimelineItem,
};
use serde_json::{Value, json};

/// Keeps its sessions in `store.json`, and works on a prompt as its text says.
const SERVER: &str = r#"#!/usr/bin/env python3
import base64, json, os, queue, sys, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit, parse_qs, unquote

if "--version" in sys.argv:
    print(os.environ.get("FAKE_VERSION", "2.0.10"))
    sys.exit()

lock = threading.RLock()
store = json.load(open("store.json")) if os.path.exists("store.json") else {}
active, streams, asked, answers, mcp = {}, [], {}, {}, {}
stops, serial, plugins, shells, bound = {}, [len(store) * 1000], [0], {}, {}
usage = {"input": 10, "output": 5, "reasoning": 1, "cache": {"read": 30, "write": 0}}

def save():
    with open("store.json", "w") as file:
        json.dump(store, file)
def new(prefix):
    with lock:
        serial[0] += 1
        return "%s_%04d" % (prefix, serial[0])
def now():
    return int(time.time() * 1000)
def emit(kind, session, **data):
    event = {"id": new("evt"), "type": kind, "created": now(), "data": {"sessionID": session, **data}}
    for stream in list(streams):
        stream.put(event)
def add(session, kind, **fields):
    message = {"id": new("msg"), "type": kind, "time": {"created": now()}, **fields}
    with lock:
        store[session]["messages"].append(message)
    return message
def end(session, outcome, kind=None, **data):
    info = store[session]["info"]
    add(session, "idle", outcome=outcome)
    info["outcome"] = outcome
    info["time"]["idle"] = max(now(), info["time"].get("idle", 0) + 1)
    info["tokens"], info["cost"] = usage, 0.5
    save()
    active.pop(session, None)
    if kind != "lost":
        emit("session.execution." + (kind or outcome), session, **data)

def say(session, message, ordinal, pieces):
    emit("session.text.started", session, assistantMessageID=message["id"], ordinal=ordinal)
    part = {"type": "text", "text": ""}
    message["content"].append(part)
    for piece in pieces:
        part["text"] += piece
        emit("session.text.delta", session, assistantMessageID=message["id"], ordinal=ordinal, delta=piece)
    emit("session.text.ended", session, assistantMessageID=message["id"], ordinal=ordinal)

def run_tool(session, message, name, status="completed", **state):
    tool = {"type": "tool", "id": new("call"), "name": name, "time": {"created": now(), "ran": now()},
            "state": {"status": "running", "input": {"command": "ls"}, "metadata": {}}}
    message["content"].append(tool)
    emit("session.tool.called", session)
    return tool

def finish_tool(session, tool, **state):
    tool["state"].update(state)
    tool["time"]["completed"] = now()
    emit("session.tool.ended", session)

def ask_paseo(session, path, body=None):
    request = urllib.request.Request(bound[session]["baseUrl"] + "/_internal/opencode/" + path,
        None if body is None else json.dumps(body).encode(), {"Authorization": "Bearer " + bound[session]["token"]})
    return json.load(urllib.request.urlopen(request))

def submit(session, message, schema):
    # The first value is refused, and the second one says why.
    try:
        ask_paseo(session, "sessions/%s/structured-output" % session, {"schema": schema, "value": {}})
    except urllib.error.HTTPError as error:
        value = {"said": json.load(error)["error"]}
    ask_paseo(session, "sessions/%s/structured-output" % session, {"schema": schema, "value": value})
    finish_tool(session, run_tool(session, message, "paseo_structured_output"), status="completed",
                content=[], metadata={"paseoStructuredOutput": value})

def plugin():
    given = json.loads(os.environ.get("OPENCODE_CONFIG_CONTENT", "{}")).get("plugins", [])
    found = [plugin["package"][len("file://"):] for plugin in given]
    found.append(os.environ["OPENCODE_CONFIG_DIR"] + "/plugins/paseo-managed-bridge")
    return any(os.path.exists(place + "/server.js") for place in found)

def work(session, text):
    active[session] = {"type": "running"}
    stops[session] = threading.Event()
    emit("session.execution.started", session)
    if text == "fail":
        return end(session, "failed", error={"type": "provider", "message": "Slow down", "status": 429})
    if text == "lost":
        for stream in list(streams):
            stream.put(None)
    model = store[session]["info"].get("model") or {"providerID": "p", "id": "m"}
    message = add(session, "assistant", agent="build", model=model, content=[])
    emit("session.step.started", session, assistantMessageID=message["id"], model=model)
    if text == "wait":
        tool = run_tool(session, message, "bash")
        stops[session].wait()
        finish_tool(session, tool, status="error", error={"type": "aborted", "message": "Stopped"})
        message["time"]["completed"] = now()
        return end(session, "interrupted", reason="user")
    if text == "serve":
        # The second shell ends with its call, and the third belongs to another session.
        for id, owner in (("sh_1", session), ("sh_2", session), ("sh_3", "other")):
            shells[id] = {"id": id, "status": "running", "command": "npm start", "metadata": {"sessionID": owner}}
        tool = run_tool(session, message, "shell")
        finish_tool(session, tool, status="completed", input={"command": "npm start", "description": " Serve "},
                    content=[], metadata={"status": "running", "shellID": "sh_1"})
    if text == "team":
        owner = new("ses")
        info = {"id": owner, "parentID": session, "title": "Look around", "agent": "look", "time": {"created": now()},
                "model": {"providerID": "p", "id": "m", "variant": "high"}, "tokens": usage, "location": {"directory": "/kid"}}
        store[owner] = {"info": info, "messages": []}
        active[owner] = {"type": "running"}
        emit("session.created", owner, parentID=session)
        add(owner, "user", text="look")
        reply = add(owner, "assistant", agent="look", model=info["model"], content=[])
        say(owner, reply, 0, ["fo", "und"])
        finish_tool(owner, run_tool(owner, reply, "bash"), status="completed", content=[{"type": "text", "text": "a.txt"}])
        reply["time"]["completed"] = now()
        end(owner, "succeeded")
        # The subagent has to show before the turn ends.
        time.sleep(0.5)
    if text in ("ask", "form", "child"):
        owner, id = session, new("req")
        if text == "child":
            owner = new("ses")
            store[owner] = {"info": {"id": owner, "parentID": session,
                                     "location": {"directory": os.getcwd() + "/child"}}, "messages": []}
            store["gone"] = {"info": {"id": "gone", "parentID": owner, "location": {"directory": "/gone"}}, "messages": []}
            emit("session.created", owner, parentID=session)
        if text == "form":
            asked[id] = (owner, "form", {"id": id, "sessionID": owner, "title": "Setup", "fields": [
                {"key": "color", "type": "string", "title": "Color?", "options": [{"value": "r", "label": "Red"}]}]})
            for stream in list(streams):
                stream.put({"id": "e", "type": "form.created", "data": {"form": asked[id][2]}})
        else:
            asked[id] = (owner, "permission", {"id": id, "sessionID": owner, "action": "bash", "resources": ["ls"]})
            emit("permission.asked", owner, id=id)
        while id not in answers:
            time.sleep(0.005)
        if answers[id].get("decision") == "reject":
            message["time"]["completed"] = now()
            return end(session, "interrupted", reason="shutdown")
        text = json.dumps(answers[id])
    if text == "tools":
        own = "sessions/" + session
        context = ask_paseo(session, own + "/context?tools")
        ask_paseo(session, own + "/descendants/kid", {})
        found = [ask_paseo(session, own + "/%s/%s" % call, {"say": "hi"})["content"][0]["text"] for call in
                 [("tools", name) for name in context["tools"]] + [("mcp-tools", tool["name"]) for tool in context["mcpTools"]]]
        text = json.dumps([context["tools"], [tool["name"] for tool in context["mcpTools"]], found, context.get("mcpInstructions")])
    say(session, message, 0, ["Hel", "lo"])
    if text == "answer":
        submit(session, message, store[session]["messages"][-2]["metadata"]["paseoOutputSchema"])
    finish_tool(session, run_tool(session, message, "bash"), status="completed",
                content=[{"type": "text", "text": "a.txt"}])
    say(session, message, 1, [text])
    message["time"]["completed"] = now()
    message["tokens"], message["cost"] = usage, 0.5
    emit("session.step.ended", session, assistantMessageID=message["id"], tokens=usage, cost=0.5)
    end(session, "succeeded", "lost" if text == "lost" else None)

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        pass
    def answer(self, value, status=200):
        reply = b"" if value is None else json.dumps(value).encode()
        self.send_response(204 if value is None else status)
        if value is not None:
            self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)
    def stream(self):
        events = queue.Queue()
        self.send_response(200)
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        def write(text):
            raw = text.encode()
            self.wfile.write(b"%x\r\n%s\r\n" % (len(raw), raw))
            self.wfile.flush()
        write("data: " + json.dumps({"id": "c", "type": "server.connected", "data": {}}) + "\n\n")
        streams.append(events)
        while True:
            event = events.get()
            if event is None:
                streams.remove(events)
                self.close_connection = True
                return self.wfile.write(b"0\r\n\r\n")
            text = "data: " + json.dumps(event) + "\n\n"
            # A chunk can end anywhere.
            write(text[:9])
            write(text[9:])
    def handle_any(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        body = json.loads(raw) if raw else None
        url = urlsplit(self.path)
        query = {key: values[0] for key, values in parse_qs(url.query).items()}
        login = base64.b64encode(("opencode:" + os.environ["OPENCODE_PASSWORD"]).encode()).decode()
        if self.headers.get("Authorization") != "Basic " + login:
            return self.answer({"message": "Unauthorized"}, 401)
        if self.command != "GET":
            with open("requests.jsonl", "a") as log:
                log.write(json.dumps([self.command, url.path, body]) + "\n")
        parts = [unquote(part) for part in url.path.split("/")[1:]]
        if parts[0] != "api":
            return self.answer({"message": "No route"}, 404)
        here = os.path.realpath(query.get("location[directory]", "")) == os.getcwd()
        kind = parts[1]
        if kind == "event":
            return self.stream()
        if kind == "plugin":
            plugins[0] += 1
            own = [{"id": "paseo", "state": {"status": "active"}}] if plugin() else []
            return self.answer({"data": [{"id": "core"}] + own if here and plugins[0] > 1 else []})
        if kind == "info":
            return self.answer({"version": "2.0.29", "pid": os.getpid()})
        if kind == "config":
            return self.answer([{"type": "directory", "path": os.environ["OPENCODE_CONFIG_DIR"]}])
        if kind == "rpc":
            if parts[3] == "bind":
                bound[body["input"]["sessionID"]] = body["input"]
            return self.answer({"output": {"features": {"mcpTools": True}}})
        if kind == "provider":
            return self.answer({"data": [] if os.environ.get("FAKE_LOGGED_OUT") else [{"id": "p"}]})
        if parts[1:] == ["model", "default"]:
            return self.answer({"data": {"providerID": "p", "id": "m"}})
        if kind == "model":
            models = [{"providerID": "p", "id": id, "name": id.upper(), "enabled": True, "limit": {"context": 1000},
                       "variants": [{"id": "high"}] if id == "m" else []} for id in ("m", "n")]
            return self.answer({"data": models})
        if kind == "agent":
            return self.answer({"data": [{"id": "build", "name": "Build", "mode": "primary"},
                                         {"id": "look", "name": "Look", "mode": "subagent"}]})
        if kind == "command":
            return self.answer({"data": [{"name": "review", "description": "Reviews"}]})
        if kind == "skill":
            return self.answer({"data": [{"id": "docs", "name": "Docs"}]})
        if kind == "shell":
            place = query.get("location[directory]", "")
            if place == "/gone":
                return self.answer({"_tag": "LocationNotFoundError"}, 404)
            if self.command == "DELETE":
                shells.pop(parts[2])
                for stream in list(streams):
                    stream.put({"id": "e", "type": "shell.deleted", "data": {"id": parts[2]}})
                return self.answer(None)
            rows = [{"status": "running"}] if os.path.exists(place + "/shell") else []
            return self.answer({"data": rows + list(shells.values())})
        if kind == "mcp":
            return self.answer({"data": [{"name": name, "status": status} for name, status in mcp.items()]})
        if kind == "experimental":
            if parts[2] == "mcp":
                failed = parts[3] in ("broken", "paseo")
                mcp[parts[3]] = {"status": "failed", "error": "refused"} if failed else {"status": "connected"}
            return self.answer(None)
        if len(parts) == 2:
            if self.command == "POST":
                info = {"id": new("ses"), "time": {"created": now(), "updated": now()}, "cost": 0,
                        "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}, **body}
                store[info["id"]] = {"info": info, "messages": []}
                save()
                return self.answer({"data": info})
            rows = [row["info"] for row in store.values()]
            if "parentID" in query:
                rows = [row for row in rows if row.get("parentID") == query["parentID"]]
            return self.answer({"data": rows, "cursor": {}})
        if parts[2] == "active":
            return self.answer({"data": active})
        session, rest = parts[2], parts[3:]
        if rest == ["environment"]:
            return self.answer(None)
        if session not in store:
            return self.answer({"message": "Session not found"}, 404)
        info, messages = store[session]["info"], store[session]["messages"]
        if not rest and self.command == "PATCH":
            info.update(body)
            save()
            return self.answer(None)
        if not rest:
            return self.answer({"data": info})
        if rest[0] == "message":
            if "cursor" in query:
                order, at = query["cursor"].split("-")
            else:
                order, at = query["order"], 0
            at, limit = int(at), min(int(query["limit"]), 3)
            rows = messages if order == "asc" else messages[::-1]
            next = "%s-%d" % (order, at + limit) if at + limit < len(rows) else None
            return self.answer({"data": rows[at:at + limit], "cursor": {"next": next}})
        if rest[0] in ("permission", "form") and len(rest) == 1:
            return self.answer({"data": [request for owner, kind, request in asked.values()
                                         if owner == session and kind == rest[0]]})
        if rest[0] in ("permission", "form"):
            if rest[1] not in asked:
                return self.answer({"message": "Request not found"}, 404)
            del asked[rest[1]]
            answers[rest[1]] = body or {"decision": "reject"}
            return self.answer(None)
        if rest[0] == "inbox":
            return self.answer({"data": []})
        if rest[0] == "interrupt":
            self.answer({"interrupted": True})
            return stops[session].set()
        if rest[0] == "revert":
            if rest[1] == "stage":
                info["staged"] = body["messageID"]
                return self.answer({"data": {}})
            ids = [message["id"] for message in messages]
            del messages[ids.index(info.pop("staged")):]
            save()
            return self.answer(None)
        if rest[0] in ("agent", "model"):
            info[rest[0]] = body[rest[0]]
            save()
            return self.answer(None)
        if rest[0] in ("prompt", "command", "compact"):
            text = body.get("text", "")
            if text == "refuse":
                return self.answer({"message": "Too long"}, 400)
            if text == "exit":
                os._exit(3)
            if rest[0] != "compact":
                add(session, "user", text=text, files=body["files"], metadata=body.get("metadata"))
            if text == "lost":
                add(session, "user", text="From the terminal")
            if body.get("delivery") != "steer":
                threading.Thread(target=work, args=(session, text), daemon=True).start()
            return self.answer({"data": {}} if rest[0] != "command" else None)
        self.answer({"message": "No route"}, 404)
    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = handle_any

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#;

fn server(dir: &Path) -> PathBuf {
    let path = dir.join("fake-opencode");
    fs::write(&path, SERVER).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Keeps the user's own OpenCode out of the test.
fn isolated(dir: &Path) -> BTreeMap<String, String> {
    let path = |name| dir.join(name).to_string_lossy().into_owned();
    [
        ("OPENCODE_CONFIG_DIR".to_owned(), path("config")),
        ("XDG_STATE_HOME".to_owned(), path("state")),
    ]
    .into()
}

fn spec(dir: &Path) -> ProviderLaunchSpec {
    ProviderLaunchSpec {
        provider_id: "opencode".to_owned(),
        label: "OpenCode".to_owned(),
        kind: ProviderKind::OpenCode,
        executable: server(dir),
        args: Vec::new(),
        env: isolated(dir),
        cwd: dir.canonicalize().unwrap(),
        model: Some("p/m".to_owned()),
        mode_id: None,
        thinking_option_id: Some("high".to_owned()),
        provider_options: BTreeMap::new(),
        resume_session_id: None,
        native_handle: None,
        system_prompt: Some("Be brief.".to_owned()),
        mcp_servers: BTreeMap::new(),
        disallowed_tools: Vec::new(),
        tool_policy: None,
        launch_wrap: Vec::new(),
        instruction_receipt: None,
        plugin_instructions: false,
        opencode_service: false,
    }
}

fn provider(dir: &Path, env: &[(&str, &str)]) -> ResolvedProviderConfig {
    let env = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .chain(isolated(dir));
    let input = ProviderOverrideInput {
        command: Some(vec![server(dir).to_string_lossy().into_owned()]),
        env: Some(env.collect()),
        ..ProviderOverrideInput::default()
    };
    resolve_provider_registry(&BTreeMap::from([("opencode".to_owned(), input)]))
        .into_iter()
        .find(|provider| provider.id == "opencode")
        .unwrap()
}

/// The changes the server was asked for, each as its method, path and body.
fn requests(dir: &Path) -> Vec<(String, String, Value)> {
    let log = fs::read_to_string(dir.join("requests.jsonl")).unwrap_or_default();
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn last_request(dir: &Path, end: &str) -> Value {
    let found = requests(dir).into_iter().rfind(|row| row.1.ends_with(end));
    found.unwrap_or_else(|| panic!("no request to {end}")).2
}

async fn send(session: &mut ProviderSession, text: &str) {
    let input = ClaudePromptInput::Text(text.to_owned());
    session.send_prompt(input).await.unwrap();
}

async fn next(session: &mut ProviderSession) -> AgentStreamEvent {
    let event = tokio::time::timeout(Duration::from_secs(10), session.next_event());
    event.await.expect("an event").unwrap()
}

/// The rows until the turn ends, each as `kind text`, and its end.
async fn turn(session: &mut ProviderSession) -> (Vec<String>, AgentStreamEvent) {
    let mut rows: Vec<String> = Vec::new();
    loop {
        match next(session).await {
            AgentStreamEvent::Timeline { item, .. } => match *item {
                AgentTimelineItem::AssistantMessage { text, .. } => match rows.last_mut() {
                    Some(row) if row.starts_with("text ") => row.push_str(&text),
                    _ => rows.push(format!("text {text}")),
                },
                AgentTimelineItem::ToolCall { name, status, .. } => {
                    rows.push(format!("{name} {status:?}"));
                }
                other => rows.push(format!("{other:?}")),
            },
            end @ (AgentStreamEvent::TurnCompleted { .. }
            | AgentStreamEvent::TurnFailed { .. }
            | AgentStreamEvent::TurnCanceled { .. }) => return (rows, end),
            _ => {}
        }
    }
}

async fn asked(session: &mut ProviderSession) -> AgentPermissionRequest {
    loop {
        if let AgentStreamEvent::PermissionRequested { request, .. } = next(session).await {
            return *request;
        }
    }
}

fn allow(action: Option<&str>, answers: Option<Value>) -> AgentPermissionResponse {
    AgentPermissionResponse::Allow {
        selected_action_id: action.map(str::to_owned),
        updated_input: answers.map(|answers| [("answers".to_owned(), answers)].into()),
        updated_permissions: None,
    }
}

#[tokio::test]
async fn a_turn_shows_each_row_once_and_measures_itself() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        requests(dir.path())[0].2["model"],
        json!({"providerID": "p", "id": "m", "variant": "high"})
    );
    let instructions = last_request(dir.path(), "/instructions/entries/paseo");
    assert_eq!(instructions, json!({"value": "Be brief."}));
    let commands = session.list_commands();
    let names: Vec<&str> = commands.iter().map(|own| own.name.as_str()).collect();
    assert_eq!(names, ["compact", "summarize", "review", "docs"]);

    for text in ["one", "lost"] {
        send(&mut session, text).await;
        let (mut rows, end) = turn(&mut session).await;
        rows.dedup();
        // The running tool can end before Paseo reads it.
        rows.retain(|row| row != "bash Running");
        let other = rows
            .first()
            .is_some_and(|row| row.contains("From the terminal"));
        assert_eq!(other, text == "lost", "another client's prompt: {rows:?}");
        rows.retain(|row| !row.starts_with("UserMessage"));
        assert_eq!(
            rows,
            ["text Hello", "bash Completed", &format!("text \n\n{text}")],
            "{text}"
        );
        let AgentStreamEvent::TurnCompleted { usage, metrics, .. } = end else {
            panic!("{end:?}");
        };
        assert_eq!(usage.unwrap().total_cost_usd, Some(0.5));
        let metrics = metrics.unwrap();
        assert_eq!(metrics[0].value, "p/m (high)");
    }
    assert!(session.confirm_can_stop_runtime().await);
    fs::write(dir.path().join("shell"), "").unwrap();
    assert!(!session.confirm_can_stop_runtime().await);

    send(&mut session, "/review the /docs").await;
    turn(&mut session).await;
    let command = last_request(dir.path(), "/command");
    assert_eq!(
        (&command["name"], &command["text"]),
        (&json!("review"), &json!("the @docs"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_structured_answer_comes_through_the_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    let schema =
        json!({"type": "object", "required": ["said"], "properties": {"said": {"type": "string"}}});
    let answer = "assistant_message {\"said\":\"Invalid structured output: data: \\\"said\\\" is a required property\"}";
    let input = || ClaudePromptInput::Text("answer".to_owned());
    session
        .send_structured_prompt(input(), &schema)
        .await
        .unwrap();
    let (mut rows, end) = turn(&mut session).await;
    rows.retain(|row| row != "bash Running");
    let shown = answer.replace("assistant_message", "text");
    assert_eq!(rows, [shown.as_str(), "bash Completed"]);
    assert!(
        matches!(end, AgentStreamEvent::TurnCompleted { .. }),
        "{end:?}"
    );

    let input = ClaudePromptInput::Text("one".to_owned());
    session
        .send_structured_prompt(input, &schema)
        .await
        .unwrap();
    let (rows, end) = turn(&mut session).await;
    assert!(rows.iter().all(|row| row.starts_with("bash")), "{rows:?}");
    let AgentStreamEvent::TurnFailed { error, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(
        error,
        "OpenCode finished without submitting the required structured output"
    );
    send(&mut session, "two").await;
    let (rows, _) = turn(&mut session).await;
    assert_eq!(rows[0], "text Hello", "the next turn has no schema");
    let invalid = json!({"type": "nothing"});
    let input = ClaudePromptInput::Text("one".to_owned());
    let refused = session.send_structured_prompt(input, &invalid).await;
    assert!(refused.is_err());
    let id = session.session_id().unwrap();
    session.close().await.unwrap();

    let provider = provider(dir.path(), &[]);
    let imported = read_importable_session(&provider, &id, dir.path(), None);
    let history = imported.await.unwrap().history;
    let texts = history.iter().filter_map(|row| {
        let item = json!(row.item);
        let text = item["text"].as_str()?;
        Some(format!("{} {}", item["type"].as_str()?, text.trim()))
    });
    assert_eq!(
        texts.collect::<Vec<_>>(),
        [
            "user_message answer",
            answer,
            "user_message one",
            "user_message two",
            "assistant_message Hello",
            "assistant_message two",
        ]
    );
}

#[tokio::test]
async fn a_turn_ends_as_opencode_ended_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    send(&mut session, "fail").await;
    let (_, end) = turn(&mut session).await;
    let AgentStreamEvent::TurnFailed { error, code, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(
        (error.as_str(), code.as_deref()),
        ("Slow down", Some("429"))
    );

    let refused = ClaudePromptInput::Text("refuse".to_owned());
    let error = session.send_prompt(refused).await.unwrap_err();
    assert!(error.to_string().contains("Too long"), "{error}");
    assert!(session.can_stop_runtime());

    send(&mut session, "wait").await;
    loop {
        if let AgentStreamEvent::Timeline { .. } = next(&mut session).await {
            break;
        }
    }
    session.steer("and this").await.unwrap();
    let steered = last_request(dir.path(), "/prompt");
    assert_eq!(
        (&steered["text"], &steered["delivery"]),
        (&json!("and this"), &json!("steer"))
    );
    for command in ["/review it", "/compact"] {
        let refused = session.steer(command).await.unwrap_err();
        assert!(matches!(refused, ClaudeError::CannotSteer { .. }));
    }
    session.interrupt(false).await.unwrap();
    assert!(session.can_stop_runtime(), "the turn is over");
    let (rows, end) = turn(&mut session).await;
    assert_eq!(rows, ["bash Failed"]);
    assert!(matches!(end, AgentStreamEvent::TurnCanceled { .. }));

    let exit = ClaudePromptInput::Text("exit".to_owned());
    let _ = session.send_prompt(exit).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !format!("{:?}", session.process_state()).starts_with("Exited") {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn permissions_and_questions_wait_for_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    // A subagent asks too.
    for (text, action) in [("ask", "always"), ("child", "once")] {
        send(&mut session, text).await;
        let request = asked(&mut session).await;
        assert_eq!(
            (request.name.as_str(), request.description.as_deref()),
            ("bash", Some("ls"))
        );
        let response = allow(Some(action), None);
        session
            .respond_permission(&request.id, response)
            .await
            .unwrap();
        let (rows, _) = turn(&mut session).await;
        let last = format!("text \n\n{{\"decision\": \"{action}\"}}");
        assert_eq!(rows.last(), Some(&last));
    }
    // The subagent of the subagent worked in a directory that is gone.
    assert!(session.confirm_can_stop_runtime().await);
    let shell = dir.path().join("child/shell");
    fs::create_dir(dir.path().join("child")).unwrap();
    fs::write(&shell, "").unwrap();
    assert!(!session.confirm_can_stop_runtime().await);

    send(&mut session, "form").await;
    let request = asked(&mut session).await;
    let response = allow(None, Some(json!({"Color?": "Red"})));
    session
        .respond_permission(&request.id, response)
        .await
        .unwrap();
    let (rows, _) = turn(&mut session).await;
    assert_eq!(
        rows.last().unwrap(),
        "text \n\n{\"answer\": {\"color\": \"r\"}}"
    );

    send(&mut session, "ask").await;
    let request = asked(&mut session).await;
    let deny = AgentPermissionResponse::Deny {
        selected_action_id: None,
        message: None,
        interrupt: None,
    };
    session.respond_permission(&request.id, deny).await.unwrap();
    let (_, end) = turn(&mut session).await;
    assert!(matches!(end, AgentStreamEvent::TurnCanceled { .. }));

    // Switched on, it answers what waits already and what comes later.
    send(&mut session, "ask").await;
    asked(&mut session).await;
    let on = BTreeMap::from([("auto_accept".to_owned(), json!(true))]);
    session.apply_options(&on).await.unwrap();
    for _ in 0..2 {
        let (rows, _) = turn(&mut session).await;
        assert_eq!(rows.last().unwrap(), "text \n\n{\"decision\": \"once\"}");
        send(&mut session, "ask").await;
    }
    turn(&mut session).await;
    session.close().await.unwrap();
}

#[tokio::test]
async fn subagents_show_live_and_after_a_restart() {
    /// The rows of the subagent, with its text joined, and its states.
    fn read(events: &[AgentStreamEvent]) -> (Vec<String>, Vec<Value>) {
        let (mut rows, mut states) = (Vec::<String>::new(), Vec::new());
        for event in events {
            match event {
                AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                    let mut state = json!(subagent);
                    state.as_object_mut().unwrap().remove("id");
                    states.push(state);
                }
                AgentStreamEvent::ProviderSubagentTimeline { item, .. } => {
                    let item = json!(item);
                    let text = item["text"].as_str().or(item["status"].as_str());
                    let row = format!("{} {}", item["type"].as_str().unwrap(), text.unwrap());
                    match rows.last_mut() {
                        Some(last)
                            if last.starts_with("assistant") && row.starts_with("assistant") =>
                        {
                            last.push_str(text.unwrap());
                        }
                        _ => rows.push(row),
                    }
                }
                _ => {}
            }
        }
        // The running tool can end before Paseo reads it.
        rows.retain(|row| row != "tool_call running");
        (rows, states)
    }
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    send(&mut session, "team").await;
    let mut events = Vec::new();
    while !matches!(events.last(), Some(AgentStreamEvent::TurnCompleted { .. })) {
        events.push(next(&mut session).await);
    }
    let rows = [
        "user_message look",
        "assistant_message found",
        "tool_call completed",
    ];
    let state = json!({"title": "Look around", "status": "completed", "cwd": "/kid",
        "subtitle": "look · m · High · 46 tokens"});
    let (live, states) = read(&events);
    assert_eq!(live, rows);
    assert_eq!(states.last(), Some(&state));
    let id = session.session_id().unwrap();
    session.close().await.unwrap();

    let mut again = spec(dir.path());
    again.resume_session_id = Some(id.clone());
    let mut session = ProviderSession::start_non_claude(again).await.unwrap();
    let mut history = session.take_child_history().unwrap();
    let restored = tokio::time::timeout(Duration::from_secs(10), history.recv());
    let restored = restored.await.unwrap().unwrap();
    let restored: Vec<_> = restored.into_iter().map(|entry| entry.event).collect();
    let expected = (rows.map(str::to_owned).to_vec(), vec![state]);
    assert_eq!(read(&restored), expected);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = Vec::new();
    while let Some(event) = session.try_next_event() {
        again.push(event);
    }
    assert_eq!(read(&again), (Vec::new(), Vec::new()), "the earlier rows");
    session.close().await.unwrap();

    let provider = provider(dir.path(), &[]);
    let imported = read_importable_session(&provider, &id, dir.path(), None)
        .await
        .unwrap();
    let children: Vec<_> = imported
        .children
        .into_iter()
        .map(|entry| entry.event)
        .collect();
    assert_eq!(read(&children), expected);
}

#[tokio::test]
async fn a_session_resumes_rewinds_and_imports() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    let id = first.session_id().unwrap();
    for text in ["one", "two"] {
        send(&mut first, text).await;
        turn(&mut first).await;
    }
    first.set_mode("plan").await.unwrap();
    // The other model has no such variant.
    first.set_model(Some("p/n")).await.unwrap();
    let model = last_request(dir.path(), "/model");
    assert_eq!(model, json!({"model": {"providerID": "p", "id": "n"}}));
    let config = loop {
        if let AgentStreamEvent::SessionConfigChanged { config, .. } = next(&mut first).await {
            break config;
        }
    };
    assert_eq!(config.thinking_option_id, None);
    first.close().await.unwrap();

    let mut again = spec(dir.path());
    again.resume_session_id = Some(id.clone());
    again.model = Some("p/n".to_owned());
    again.mode_id = Some("plan".to_owned());
    again.thinking_option_id = None;
    let changes = || {
        let all = requests(dir.path()).into_iter();
        all.filter(|request| !request.1.contains("/rpc/")).count()
    };
    let before = changes();
    let mut same = ProviderSession::start_non_claude(again.clone())
        .await
        .unwrap();
    assert_eq!(changes(), before + 1, "only instructions");
    same.close().await.unwrap();
    // Settings that were cleared go back to the defaults.
    again.model = None;
    again.mode_id = None;
    // What the agent may do comes from the settings too.
    let permission = json!({"bash": "allow"});
    again.provider_options = BTreeMap::from([("permission".to_owned(), permission)]);
    let mut session = ProviderSession::start_non_claude(again).await.unwrap();
    let agent = last_request(dir.path(), "/agent");
    assert_eq!(agent, json!({"agent": "build"}));
    assert_eq!(
        last_request(dir.path(), &format!("/session/{id}")),
        json!({"permissions": [{"action": "shell", "resource": "*", "effect": "allow"}]})
    );
    let model = last_request(dir.path(), "/model");
    assert_eq!(model, json!({"model": {"providerID": "p", "id": "m"}}));
    assert_eq!(session.session_id(), Some(id.clone()));
    let mut old = 0;
    while let Some(event) = session.try_next_event() {
        old += usize::from(matches!(event, AgentStreamEvent::Timeline { .. }));
    }
    assert_eq!(old, 0, "the earlier rows");

    let prompts = session.stored_prompts().await.unwrap().unwrap();
    let texts: Vec<&str> = prompts.iter().map(|own| own.text.as_str()).collect();
    assert_eq!(texts, ["one", "two"]);
    let rewound = session
        .rewind(&prompts[1].id, AgentRewindMode::Conversation)
        .await;
    assert!(matches!(rewound, ClaudeRewindOutcome::Applied { .. }));
    let staged = last_request(dir.path(), "/revert/stage");
    assert_eq!(staged["files"], false);
    send(&mut session, "three").await;
    let (mut rows, _) = turn(&mut session).await;
    rows.retain(|row| row != "bash Running");
    // The rewind moved the reply to "one" next to the new one, where it is read again.
    assert_eq!(rows, ["text Hello", "bash Completed", "text \n\nthree"]);
    session.close().await.unwrap();

    let provider = provider(dir.path(), &[]);
    let cwd = dir.path().canonicalize().unwrap();
    let options = ImportListOptions {
        limit: 10,
        scan_limit: None,
        cwd: Some(cwd.to_string_lossy().into_owned()),
    };
    let listed = list_importable_sessions(&provider, &options).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].handle, id);
    let imported = read_importable_session(&provider, &id, &cwd, None)
        .await
        .unwrap();
    assert_eq!(imported.model.as_deref(), Some("p/m"));
    let kinds: Vec<String> = imported
        .history
        .iter()
        .map(|row| {
            let item = json!(row.item);
            let text = item["text"].as_str().unwrap_or_default().trim();
            format!("{} {text}", item["type"].as_str().unwrap())
        })
        .collect();
    let turn = |text: &str| {
        [
            format!("user_message {text}"),
            "assistant_message Hello".to_owned(),
            "tool_call ".to_owned(),
            format!("assistant_message {text}"),
        ]
    };
    assert_eq!(kinds, [turn("one"), turn("three")].concat());
    let measured: Vec<bool> = imported
        .history
        .iter()
        .map(|row| !row.turn_metrics.is_empty())
        .collect();
    assert_eq!(measured, [false, false, false, true].repeat(2));
}

#[tokio::test]
async fn mcp_servers_go_to_the_server_of_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut start = spec(dir.path());
    let paseo = json!({"type": "http", "url": "http://127.0.0.1:1/mcp/agents?callerAgentId=a"});
    let files =
        json!({"type": "stdio", "command": "mcp-files", "args": ["--ro"], "env": {"A": "b"}});
    start.mcp_servers = [("files".to_owned(), files), ("paseo".to_owned(), paseo)].into();
    // Paseo's own tools are not worth failing the agent for.
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    session.close().await.unwrap();
    let requests = requests(dir.path());
    assert_eq!(
        requests[0],
        (
            "PUT".to_owned(),
            "/api/experimental/mcp/files".to_owned(),
            json!({"config": {"type": "local", "command": ["mcp-files", "--ro"], "environment": {"A": "b"}}})
        )
    );
    let mut broken = spec(dir.path());
    let config = json!({"type": "stdio", "command": "x"});
    broken.mcp_servers = [("broken".to_owned(), config)].into();
    let error = ProviderSession::start_non_claude(broken).await.err();
    assert_eq!(
        error.as_deref(),
        Some("Failed to add OpenCode MCP server 'broken': refused")
    );
}

/// Has one tool, which says what it was called with.
const MCP: &str = r#"
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    result = {
        "initialize": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "instructions": "Be careful."},
        "tools/list": {"tools": [{"name": "read", "description": "Reads", "inputSchema": {"type": "object"}}]},
        "tools/call": {"content": [], "structuredContent": message.get("params", {}).get("arguments")},
    }[message["method"]]
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

#[tokio::test]
async fn the_service_of_the_user_takes_a_session_with_the_tools_of_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut start = spec(dir.path());
    let command = json!({"type": "stdio", "command": "python3", "args": ["-c", MCP]});
    let mut paseo = command.clone();
    paseo["url"] = json!("/mcp/agents?callerAgentId=a");
    start.mcp_servers = [("files".to_owned(), command), ("paseo".to_owned(), paseo)].into();
    start.opencode_service = true;

    let free_port = || {
        let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        free.local_addr().unwrap().port()
    };
    let (port, bridge) = (free_port(), free_port());
    let mut set = |key: &str, value: String| start.env.insert(key.to_owned(), value);
    set("PASEO_OPENCODE_BRIDGE_PORT", bridge.to_string());
    let advertised = format!("http://localhost:{bridge}");
    set("PASEO_OPENCODE_BRIDGE_URL", advertised.clone());
    let mut service = tokio::process::Command::new(&start.executable)
        .args(["serve", "--port", &port.to_string()])
        .current_dir(dir.path())
        .envs(&start.env)
        .env("OPENCODE_PASSWORD", "secret")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    while tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err()
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fs::create_dir_all(dir.path().join("state/opencode")).unwrap();
    let registered = json!({"url": format!("http://127.0.0.1:{port}"), "password": "secret",
        "pid": service.id(), "version": "2.0.29"});
    let file = dir.path().join("state/opencode/service.json");
    fs::write(file, registered.to_string()).unwrap();

    // Nothing else could run it.
    let executable = std::mem::replace(&mut start.executable, PathBuf::from("/nonexistent"));
    let mut session = ProviderSession::start_non_claude(start.clone())
        .await
        .unwrap();
    send(&mut session, "tools").await;
    let (rows, _) = turn(&mut session).await;
    let told: Value =
        serde_json::from_str(rows.last().unwrap().trim_start_matches("text")).unwrap();
    let said = r#"{"say":"hi"}"#;
    let instructions = "<mcp_instructions>\n  <server name=\"files\">\n    Be careful.\n  </server>\n</mcp_instructions>";
    assert_eq!(
        told,
        json!([["read"], ["files_read"], [said, said], instructions])
    );
    let bound = last_request(dir.path(), "/rpc/paseo.bridge/bind");
    assert_eq!(bound["input"]["baseUrl"], advertised);
    // The port serves every agent.
    let mut other = ProviderSession::start_non_claude(start.clone())
        .await
        .unwrap();
    for session in [&mut other, &mut session] {
        send(session, "tools").await;
        let (rows, _) = turn(session).await;
        assert!(rows.last().unwrap().contains("files_read"), "{rows:?}");
    }
    other.close().await.unwrap();

    let mut provider = provider(dir.path(), &[]);
    provider.command = vec!["/nonexistent".to_owned()];
    assert!(discover_provider_catalog(&provider, None).await.is_err());
    provider.opencode_service = true;
    let found = discover_provider_catalog(&provider, Some(&start.cwd)).await;
    assert_eq!(found.unwrap().models.len(), 2);
    last_request(dir.path(), "/rpc/paseo.bridge/refresh");
    let id = session.session_id().unwrap();
    let imported = read_importable_session(&provider, &id, dir.path(), None).await;
    assert!(!imported.unwrap().history.is_empty());

    for own in [id.as_str(), "kid"] {
        let sent = last_request(dir.path(), &format!("/session/{own}/environment"));
        assert_eq!(
            sent["variables"]["XDG_STATE_HOME"],
            start.env["XDG_STATE_HOME"]
        );
    }

    service.kill().await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !format!("{:?}", session.process_state()).starts_with("Exited") {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    session.close().await.unwrap();

    // Its own server loads the plugin as well, which then has to bring Paseo's tools.
    start.executable = executable;
    start.resume_session_id = Some(id);
    let before = requests(dir.path()).len();
    let mut session = ProviderSession::start_non_claude(start).await.unwrap();
    send(&mut session, "tools").await;
    let (rows, _) = turn(&mut session).await;
    let told: Value =
        serde_json::from_str(rows.last().unwrap().trim_start_matches("text")).unwrap();
    assert_eq!(told, json!([["read"], [], [said], null]));
    let added: Vec<_> = requests(dir.path())
        .split_off(before)
        .into_iter()
        .map(|request| request.1)
        .filter(|path| path.contains("/mcp/"))
        .collect();
    assert_eq!(added, ["/api/experimental/mcp/files"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn the_catalog_needs_a_connected_provider_and_a_recent_opencode() {
    let dir = tempfile::tempdir().unwrap();
    // The catalog does not belong to a workspace.
    let catalog = |env: &'static [(&'static str, &'static str)]| {
        let provider = provider(dir.path(), env);
        async move { discover_provider_catalog(&provider, None).await }
    };
    let found = catalog(&[]).await.unwrap();
    let models: Vec<&str> = found.models.iter().map(|own| own.id.as_str()).collect();
    assert_eq!(models, ["p/m", "p/n"]);
    let modes: Vec<&str> = found.modes.iter().map(|own| own.id.as_str()).collect();
    assert_eq!(modes, ["build"]);
    let error = catalog(&[("FAKE_LOGGED_OUT", "1")]).await.unwrap_err();
    assert!(error.contains("no connected providers"), "{error}");
    let error = catalog(&[("FAKE_VERSION", "2.0.9")]).await.unwrap_err();
    assert!(error.contains("2.0.10 or later"), "{error}");
}

/// The shells in the background, once they changed.
async fn background(session: &mut ProviderSession) -> Value {
    loop {
        if let AgentStreamEvent::BackgroundWorkChanged { items, .. } = next(session).await {
            return json!(items);
        }
    }
}

#[tokio::test]
async fn a_shell_left_running_shows_until_it_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = ProviderSession::start_non_claude(spec(dir.path()))
        .await
        .unwrap();
    assert_eq!(background(&mut session).await, json!([]));
    send(&mut session, "serve").await;
    let shell = json!([{"taskId": "sh_1", "kind": "shell", "description": "Serve",
        "command": "npm start", "canStop": true}]);
    assert_eq!(background(&mut session).await, shell);
    turn(&mut session).await;
    // Nobody can stop it while the server is out of reach.
    send(&mut session, "lost").await;
    let mut unreachable = shell.clone();
    unreachable[0]["canStop"] = json!(false);
    assert_eq!(background(&mut session).await, unreachable);
    assert_eq!(background(&mut session).await, shell);
    turn(&mut session).await;
    session.stop_task("sh_1").unwrap().await.unwrap();
    assert_eq!(background(&mut session).await, json!([]));
    session.close().await.unwrap();
}
