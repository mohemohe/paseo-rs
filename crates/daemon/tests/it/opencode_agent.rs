//! Agents of OpenCode 1 against a scripted server.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_core::agent_storage::AgentStorage;
use paseo_core::storage_json::OptionalNullable;
use serde_json::{Value, json};

use crate::mcp_http::post_as;
use crate::paseo_tools::Fixture;
use crate::workspace_rpc::{Client, start};

/// Asks before it runs a tool, and says how it was answered.
const SERVER: &str = r#"#!/usr/bin/env python3
import json, queue, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
if "--version" in sys.argv:
    print("1.4.0")
    sys.exit()
streams = []
def emit(kind, **props):
    for events in streams:
        events.put({"type": kind, "properties": {"sessionID": "ses_1", **props}})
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
        if path == "/global/event":
            events = queue.Queue()
            streams.append(events)
            self.send_response(200)
            self.end_headers()
            while True:
                self.wfile.write(("data: " + json.dumps(events.get()) + "\n\n").encode())
                self.wfile.flush()
        self.answer([{"name": "review"}] if path == "/command" else {})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"null")
        path = self.path.split("?")[0]
        self.answer({"id": "ses_1"})
        if path.endswith("/prompt_async") and "format" in body:
            emit("message.updated", info={"id": "m", "role": "assistant", "sessionID": "ses_1",
                "structured": {"asked": body["format"]["schema"]["title"]}, "time": {"completed": 2}})
            emit("session.idle")
        elif path.endswith("/prompt_async"):
            emit("permission.asked", id="per_1", permission="bash", metadata={"command": "ls"})
        elif "/permissions/" in path:
            part = {"id": "p", "sessionID": "ses_1", "messageID": "m", "type": "text",
                    "text": "Answered " + body["response"], "time": {"start": 1, "end": 2}}
            emit("message.part.updated", part=part)
            emit("session.idle")
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Handler).serve_forever()
"#;

fn install(dir: &Path) -> PathBuf {
    let opencode = dir.join("fake-opencode");
    fs::write(&opencode, SERVER).unwrap();
    fs::set_permissions(&opencode, fs::Permissions::from_mode(0o755)).unwrap();
    opencode
}

fn keys(controls: &Value) -> Vec<&str> {
    let controls = controls.as_array().into_iter().flatten();
    controls.filter_map(|row| row["key"].as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_accept_is_offered_and_switches_while_the_agent_runs() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let opencode = install(home.path());
    let config = json!({"version": 1, "agents": {"providers": {"opencode": {
        "command": [opencode], "options": {"auto_accept": true, "permission": "ask"},
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;

    let draft = json!({"provider": "opencode", "cwd": cwd.path(), "model": "acme/large"});
    let request = json!({"type": "provider.controls.list.request", "draftConfig": draft});
    let offered = client
        .request(request, "provider.controls.list.response")
        .await;
    assert_eq!(keys(&offered["controls"]), ["auto_accept"], "{offered}");
    let request =
        json!({"type": "list_commands_request", "agentId": "draft", "draftConfig": draft});
    let listed = client.request(request, "list_commands_response").await;
    assert_eq!(listed["commands"][2]["name"], "review", "{listed}");

    let created = client
        .request(
            json!({"type": "agent.create.request", "config": draft}),
            "agent.create.response",
        )
        .await;
    let agent = &created["agent"];
    let id = &agent["id"];
    assert_eq!(keys(&agent["controls"]), ["auto_accept"], "{created}");
    for (options, error) in [
        (
            json!({"permission": "allow"}),
            "providerOptions.permission: cannot change on a running session",
        ),
        (
            json!({"auto_accept": "yes"}),
            "providerOptions.auto_accept: Invalid input: expected boolean, received string",
        ),
    ] {
        let request = json!({"type": "agent.config.apply.request", "agentId": id,
            "config": {"options": options}});
        let refused = client.request(request, "agent.config.apply.response").await;
        assert_eq!(refused["accepted"], false, "{refused}");
        assert!(refused.to_string().contains(error), "{refused}");
    }
    // The reset goes back to what the provider is configured with.
    for auto_accept in [json!(false), Value::Null] {
        let request = json!({"type": "agent.config.apply.request", "agentId": id,
            "config": {"options": {"auto_accept": auto_accept, "permission": null}}});
        let applied = client.request(request, "agent.config.apply.response").await;
        assert_eq!(applied["accepted"], true, "{applied}");
    }
    let sent = client
        .request(
            json!({"type": "send_agent_message_request", "agentId": id, "text": "go"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let fetch = json!({"type": "fetch_agent_timeline_request", "agentId": id,
        "direction": "tail", "projection": "canonical"});
    let answered = async {
        loop {
            let timeline = client
                .request(fetch.clone(), "fetch_agent_timeline_response")
                .await;
            if timeline.to_string().contains("Answered once") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), answered)
        .await
        .expect("the permission waits for the user");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_answer_follows_the_schema_of_the_request() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let opencode = install(home.path());
    let config =
        json!({"version": 1, "agents": {"providers": {"opencode": {"command": [opencode]}}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({"type": "agent.create.request", "initialPrompt": "go",
                "outputSchema": {"type": "object", "title": "Answer"},
                "config": {"provider": "opencode", "cwd": cwd.path(), "model": "acme/large"}}),
            "agent.create.response",
        )
        .await;
    let fetch = json!({"type": "fetch_agent_timeline_request", "agentId": created["agent"]["id"],
        "direction": "tail", "projection": "canonical"});
    let answered = async {
        loop {
            let timeline = client
                .request(fetch.clone(), "fetch_agent_timeline_response")
                .await;
            let mut rows = timeline["entries"].as_array().into_iter().flatten();
            if rows.any(|row| row["item"]["text"] == r#"{"asked":"Answer"}"#) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), answered)
        .await
        .expect("the answer shows");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_never_asks_passes_that_on_to_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = json!({"command": [install(dir.path())]});
    let config = json!({"agents": {"providers": {"opencode": opencode}}});
    let mut f = Fixture::new(Some(config)).await;
    let parent = f.id.clone();
    let child = json!({"title": "Child", "provider": "opencode/acme/large", "initialPrompt": "go"});
    let refused = f.call_tool(&parent, "create_agent", child.clone()).await;
    assert_eq!(refused["isError"], true, "{refused}");
    let error = refused.to_string();
    assert!(error.contains("cannot inherit mode"), "{error}");
    assert!(error.contains("build, plan"), "{error}");

    let mode = json!({"type": "set_agent_mode_request", "agentId": parent,
        "modeId": "bypassPermissions"});
    let set = f.client.request(mode, "set_agent_mode_response").await;
    assert_eq!(set["accepted"], true, "{set}");
    let created = f.call_tool(&parent, "create_agent", child).await;
    assert_eq!(created["isError"], false, "{created}");
    let id = &created["structuredContent"]["agentId"];
    let fetch = json!({"type": "fetch_agent_request", "agentId": id});
    let agent = f.client.request(fetch, "fetch_agent_response").await;
    assert_eq!(agent["agent"]["options"]["auto_accept"], true, "{agent}");
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_stop_asking_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = json!({"command": [install(dir.path())]});
    let config = json!({"agents": {"providers": {"opencode": opencode}}});
    let mut f = Fixture::new(Some(config)).await;
    let user = f.id.clone();
    let mut agents = Vec::new();
    for mode in ["build", "nope", "full-access"] {
        let args = json!({"title": "Child", "provider": "opencode/acme/large",
            "initialPrompt": "go", "settings": {"modeId": mode}});
        agents.push(f.call_tool(&user, "create_agent", args).await);
    }
    let error = agents[1].to_string();
    assert!(error.contains("Invalid mode 'nope'"), "{error}");
    assert!(error.contains("build, plan"), "{error}");

    let asks = agents[0]["structuredContent"]["agentId"].as_str().unwrap();
    let on = json!({"agentId": asks, "settings": {"features": {"auto_accept": true}}});
    let own = async |name: &str, args: &Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}});
        post_as(&f.daemon, asks, call).await["result"].take()
    };
    let refused = own("update_agent", &on).await;
    let error = refused.to_string();
    assert!(error.contains("cannot enable unattended"), "{error}");
    let plan = json!({"agentId": asks, "modeId": "plan"});
    let planned = own("set_agent_mode", &plan).await;
    assert_eq!(planned["isError"], false, "{planned}");
    // Its parent can.
    let changed = f.call_tool(&user, "update_agent", on).await;
    assert_eq!(changed["isError"], false, "{changed}");

    // What older versions called full access.
    let id = &agents[2]["structuredContent"]["agentId"];
    let fetch = json!({"type": "fetch_agent_request", "agentId": id});
    let agent = f.client.request(fetch, "fetch_agent_response").await;
    assert_eq!(agent["agent"]["options"]["auto_accept"], true, "{agent}");
    assert_eq!(agent["agent"]["currentModeId"], "build", "{agent}");

    // An agent saved by such a version keeps what the mode meant.
    let id = asks.to_owned();
    drop(f.client);
    f.daemon.shutdown().await.unwrap();
    let storage = AgentStorage::new(f.home.path().join("agents"));
    let saved = storage.update_with(&id, |record| {
        let mode = || OptionalNullable::Value("full-access".to_owned());
        record.last_mode_id = mode();
        if let OptionalNullable::Value(config) = &mut record.config {
            config.mode_id = mode();
            config.provider_options = OptionalNullable::Missing;
        }
    });
    saved.unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let sent = json!({"type": "send_agent_message_request", "agentId": id, "text": "go"});
    let sent = client.request(sent, "send_agent_message_response").await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let fetch = json!({"type": "fetch_agent_request", "agentId": id});
    let agent = client.request(fetch, "fetch_agent_response").await;
    assert_eq!(agent["agent"]["options"]["auto_accept"], true, "{agent}");
    assert_eq!(agent["agent"]["currentModeId"], "build", "{agent}");
    let ready = json!({"type": "agent.config.apply.request", "agentId": id,
        "config": {"modeId": "plan", "options": {"auto_accept": false}}});
    let applied = client.request(ready, "agent.config.apply.response").await;
    assert_eq!(applied["accepted"], true, "{applied}");
    let sent = json!({"type": "send_agent_message_request", "agentId": id, "text": "go",
        "sessionMode": "full-access"});
    let sent = client.request(sent, "send_agent_message_response").await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let fetch = json!({"type": "fetch_agent_request", "agentId": id});
    let agent = client.request(fetch, "fetch_agent_response").await;
    assert_eq!(agent["agent"]["options"]["auto_accept"], true, "{agent}");
    assert_eq!(agent["agent"]["currentModeId"], "build", "{agent}");
    daemon.shutdown().await.unwrap();
}
