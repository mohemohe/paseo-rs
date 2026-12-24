//! Agents of a provider that a plugin contributes through `runAcpProvider`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::workspace_rpc::{Client, start};

const PLUGIN: &str = r#"
import { runAcpProvider } from "@getpaseo/plugin/server/acp";
export default function contribute(server) {
  server.registerProvider(runAcpProvider({
    id: "example-acp",
    label: "Example ACP",
    command: ["example-acp", "--stdio"],
  }));
  return () => {};
}
"#;

/// An ACP agent that asks before it edits and saves its sessions.
pub(crate) const AGENT: &str = r#"#!/usr/bin/env python3
import json, os, sys
root = os.path.dirname(os.path.abspath(__file__))
def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def update(value):
    send({"method": "session/update", "params": {"sessionId": session, "update": value}})
def say(text):
    update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
session, asked = "saved-1", None
state = {"modes": {"currentModeId": "ask", "availableModes": [
    {"id": "ask", "name": "Ask"}, {"id": "code", "name": "Code"}]},
    "configOptions": [{"id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": "small", "options": [
            {"value": "small", "name": "Small"}, {"value": "large", "name": "Large"}]}]}
for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {})
    with open(root + "/requests.jsonl", "a") as log:
        log.write(json.dumps({"method": method, "params": params, "result": message.get("result"),
            "argv": sys.argv[1:], "marker": os.environ.get("EXAMPLE_MARKER"),
            "password": os.environ.get("PASEO_PASSWORD")}) + "\n")
    if method is None:
        chosen = message["result"]["outcome"].get("optionId")
        say("Edited." if chosen == "yes" else "Left alone.")
        send({"id": asked, "result": {"stopReason": "end_turn"}})
        continue
    result = {}
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True,
            "sessionCapabilities": {"list": {}}}}
    elif method == "session/list":
        result = {"sessions": [{"sessionId": session, "cwd": root + "/project", "title": "Saved work",
            "updatedAt": "2026-12-01T00:00:00.000Z"}]}
    elif method == "session/new":
        result = {"sessionId": session, **state}
    elif method == "session/load":
        assert params["sessionId"] == session
        update({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old prompt"}})
        say("old answer")
        result = state
    elif method == "session/set_mode":
        state["modes"]["currentModeId"] = params["modeId"]
    elif method == "session/set_config_option":
        state["configOptions"][0]["currentValue"] = params["value"]
        result = {"configOptions": state["configOptions"]}
    elif method == "session/prompt":
        text = params["prompt"][0]["text"]
        if text == "edit":
            asked = message["id"]
            send({"id": 900, "method": "session/request_permission", "params": {"sessionId": session,
                "toolCall": {"toolCallId": "call-1", "title": "Edit main.rs", "kind": "edit"},
                "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}})
            continue
        if text == "upgrade":
            state["configOptions"][0]["currentValue"] = "large"
            update({"sessionUpdate": "config_option_update", "configOptions": state["configOptions"]})
        say("You said ")
        say(text)
        result = {"stopReason": "end_turn"}
    if "id" in message:
        send({"id": message["id"], "result": result})
"#;

pub(crate) struct Fixture {
    pub(crate) home: TempDir,
    pub(crate) cwd: PathBuf,
}

impl Fixture {
    pub(crate) fn new(installed: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let (cwd, plugin) = (root.join("project"), root.join("acp-example"));
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("paseo-plugin.json"),
            r#"{"id":"acp-example","requirements":{"paseo":">=0.22.0"}}"#,
        )
        .unwrap();
        fs::write(plugin.join("index.server.ts"), PLUGIN).unwrap();
        let agent = root.join("fake-acp");
        fs::write(&agent, AGENT).unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
        let mut provider = json!({"env": {"EXAMPLE_MARKER": "from-config"}});
        if installed {
            provider["command"] = json!([agent, "--stdio"]);
        }
        // Keep the CLIs installed on this machine out of the snapshot.
        let mut providers = json!({"example-acp": provider});
        for id in [
            "claude",
            "codex",
            "copilot",
            "opencode",
            "pi",
            "omp",
            "antigravity",
            "muse",
        ] {
            providers[id] = json!({"enabled": false});
        }
        fs::write(
            root.join("config.json"),
            json!({
                "version": 1,
                "pluginsEnabled": true,
                "plugins": {"acp-example": {"source": "directory", "path": plugin, "enabled": true}},
                "agents": {"providers": providers},
            })
            .to_string(),
        )
        .unwrap();
        Self { home, cwd }
    }

    pub(crate) fn requests(&self, method: &str) -> Vec<Value> {
        fs::read_to_string(self.home.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request["method"] == method)
            .collect()
    }
}

pub(crate) async fn wait_for_plugin(client: &mut Client) {
    for _ in 0..100 {
        let list = client
            .request(
                json!({"type": "plugin.list.request"}),
                "plugin.list.response",
            )
            .await;
        if list["plugins"][0]["status"] == "running" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the plugin did not start");
}

async fn entry(client: &mut Client, cwd: &Path) -> Value {
    entry_for(
        client,
        json!({"type": "get_providers_snapshot_request", "cwd": cwd}),
    )
    .await
}

async fn entry_for(client: &mut Client, request: Value) -> Value {
    for _ in 0..100 {
        let snapshot = client
            .request(request.clone(), "get_providers_snapshot_response")
            .await;
        let entry = snapshot["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["provider"] == "example-acp")
            .cloned();
        if let Some(entry) = entry.filter(|entry| entry["status"] != "loading") {
            return entry;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the provider never appeared");
}

async fn agent(client: &mut Client, id: &Value) -> Value {
    client
        .request(
            json!({"type": "fetch_agent_request", "agentId": id}),
            "fetch_agent_response",
        )
        .await["agent"]
        .clone()
}

async fn wait_for_agent(client: &mut Client, id: &Value, ready: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..100 {
        last = agent(client, id).await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the agent never got there: {last}");
}

async fn prompt(client: &mut Client, id: &Value, text: &str) {
    let ack = client
        .request(
            json!({"type": "send_agent_message_request", "agentId": id, "text": text}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
}

/// The messages of the timeline as `(type, text)`.
async fn messages(client: &mut Client, id: &Value) -> Vec<(String, String)> {
    let timeline = client
        .request(
            json!({"type": "fetch_agent_timeline_request", "agentId": id, "direction": "tail",
                "projection": "projected"}),
            "fetch_agent_timeline_response",
        )
        .await;
    timeline["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| {
            let item = &entry["item"];
            Some((
                item["type"].as_str()?.to_owned(),
                item["text"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn said(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(kind, text)| ((*kind).to_owned(), (*text).to_owned()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_provider_runs_agents_and_resumes_them_after_a_restart() {
    let f = Fixture::new(true);
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;

    let entry = entry(&mut client, &f.cwd).await;
    assert_eq!(entry["status"], "ready", "{entry}");
    let models: Vec<_> = entry["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| (model["id"].clone(), model["isDefault"].clone()))
        .collect();
    assert_eq!(
        models,
        [
            (json!("small"), json!(true)),
            (json!("large"), json!(false))
        ],
        "{entry}"
    );
    assert_eq!(entry["modes"][1]["id"], "code");
    let status = client
        .request(
            json!({"type": "daemon.get_status.request"}),
            "daemon.get_status.response",
        )
        .await;
    let listed = status["providers"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|entry| entry["provider"] == "example-acp" && entry["available"] == true),
        "{status}"
    );

    let created = client
        .request(
            json!({"type": "create_agent_request", "config": {
                "provider": "example-acp", "cwd": f.cwd, "model": "large", "modeId": "code"}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let id = &created["agentId"];
    let opened = f.requests("session/new").pop().unwrap();
    assert_eq!(opened["argv"], json!(["--stdio"]));
    assert_eq!(opened["marker"], "from-config");
    assert_eq!(opened["password"], Value::Null);
    assert_eq!(
        f.requests("session/set_mode").last().unwrap()["params"]["modeId"],
        "code"
    );

    prompt(&mut client, id, "hello").await;
    let idle = wait_for_agent(&mut client, id, |agent| agent["status"] == "idle").await;
    assert_eq!(
        idle["persistence"]["sessionId"],
        r#"plugin:{"version":1,"data":{"sessionId":"saved-1"}}"#
    );
    assert_eq!(idle["currentModeId"], "code", "{idle}");
    let first = [
        ("user_message", "hello"),
        ("assistant_message", "You said hello"),
    ];
    assert_eq!(messages(&mut client, id).await, said(&first));

    prompt(&mut client, id, "edit").await;
    let asking = wait_for_agent(&mut client, id, |agent| {
        agent["pendingPermissions"]
            .as_array()
            .is_some_and(|pending| !pending.is_empty())
    })
    .await;
    client
        .send_session(json!({
            "type": "agent_permission_response",
            "agentId": id,
            "requestId": asking["pendingPermissions"][0]["id"],
            "response": {"behavior": "allow"},
        }))
        .await;
    wait_for_agent(&mut client, id, |agent| {
        agent["status"] == "idle" && agent["pendingPermissions"] == json!([])
    })
    .await;
    assert_eq!(
        messages(&mut client, id).await.last(),
        said(&[("assistant_message", "Edited.")]).last()
    );

    let mode = client
        .request(
            json!({"type": "set_agent_mode_request", "agentId": id, "modeId": "ask"}),
            "set_agent_mode_response",
        )
        .await;
    assert_eq!(mode["accepted"], true, "{mode}");
    drop(client);
    daemon.shutdown().await.unwrap();

    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    prompt(&mut client, id, "again").await;
    wait_for_agent(&mut client, id, |agent| agent["status"] == "idle").await;
    let loaded = f.requests("session/load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0]["params"]["sessionId"], "saved-1");
    let messages = messages(&mut client, id).await;
    assert_eq!(
        messages[messages.len() - 2..],
        said(&[
            ("user_message", "again"),
            ("assistant_message", "You said again")
        ]),
    );
    // The history the agent replays is already in the timeline.
    assert!(
        !messages.iter().any(|(_, text)| text.starts_with("old")),
        "{messages:?}"
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_provider_without_its_executable_is_unavailable() {
    let f = Fixture::new(false);
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let entry = entry(&mut client, &f.cwd).await;
    assert_eq!(entry["status"], "unavailable", "{entry}");
    let created = client
        .request(
            json!({"type": "create_agent_request", "config": {
                "provider": "example-acp", "cwd": f.cwd}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_create_failed", "{created}");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_provider_wins_over_a_plugin_with_its_id() {
    let f = Fixture::new(true);
    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let provider = &mut config["agents"]["providers"]["example-acp"];
    provider["extends"] = json!("acp");
    provider["label"] = json!("Mine");
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let snapshot = client
        .request(
            json!({"type": "refresh_providers_snapshot_request", "cwd": f.cwd}),
            "refresh_providers_snapshot_response",
        )
        .await;
    assert_eq!(snapshot["acknowledged"], true, "{snapshot}");
    let entry = entry(&mut client, &f.cwd).await;
    assert_eq!(entry["label"], "Mine", "{entry}");
    assert_eq!(entry["source"], "custom", "{entry}");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_replaces_the_bundled_acp_provider_once_it_is_configured() {
    let f = Fixture::new(true);
    let plugin = f.home.path().join("acp-example/index.server.ts");
    let source = PLUGIN
        .replace(
            "runAcpProvider({",
            "{ requiresConfiguration: true, ...runAcpProvider({",
        )
        .replace("\"example-acp\",\n    label", "\"hermes\",\n    label")
        .replace("  }));\n", "  })});\n");
    fs::write(plugin, source).unwrap();
    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let provider = config["agents"]["providers"]["example-acp"].take();
    config["agents"]["providers"]
        .as_object_mut()
        .unwrap()
        .remove("example-acp");
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let create = json!({"type": "create_agent_request", "config": {
        "provider": "hermes", "cwd": f.cwd}});
    let refused = client.request(create.clone(), "status").await;
    assert_eq!(refused["error"], "Unknown provider 'hermes'", "{refused}");
    drop(client);
    daemon.shutdown().await.unwrap();

    config["agents"]["providers"]["hermes"] = provider;
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let created = client.request(create, "status").await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let agent = agent(&mut client, &created["agentId"]).await;
    let session = agent["persistence"]["sessionId"].as_str().unwrap();
    assert!(session.starts_with("plugin:"), "{agent}");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_only_catalog_is_listed_in_the_snapshot() {
    let f = Fixture::new(true);
    let source = PLUGIN.replace(
        "command:",
        "acpOptions: { workspaceOnlyCatalog: true },\n    command:",
    );
    fs::write(f.home.path().join("acp-example/index.server.ts"), source).unwrap();
    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    config["agents"]["providers"]["example-acp"]["additionalModels"] =
        json!([{"id": "extra", "label": "Extra"}]);
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let models = |entry: &Value| {
        assert_eq!(entry["status"], "ready", "{entry}");
        entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    // Without a workspace only the configured model is known.
    let global = entry_for(
        &mut client,
        json!({"type": "get_providers_snapshot_request"}),
    )
    .await;
    assert_eq!(models(&global), ["extra"]);
    let listed = entry(&mut client, &f.cwd).await;
    assert_eq!(models(&listed), ["small", "large", "extra"]);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_sessions_are_listed_imported_and_follow_the_models_the_agent_picks() {
    let f = Fixture::new(true);
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let list = json!({"type": "fetch_recent_provider_sessions_request", "cwd": f.cwd});
    let listed = client
        .request(list.clone(), "fetch_recent_provider_sessions_response")
        .await;
    let handle = r#"plugin:{"version":1,"data":{"sessionId":"saved-1"}}"#;
    let entry = &listed["entries"][0];
    assert_eq!(entry["providerId"], "example-acp", "{listed}");
    assert_eq!(entry["providerHandleId"], handle);
    assert_eq!(entry["title"], "Saved work");

    let imported = client
        .request(
            json!({"type": "import_agent_request", "providerId": "example-acp",
                "providerHandleId": handle, "cwd": f.cwd}),
            "status",
        )
        .await;
    assert_eq!(imported["status"], "agent_resumed", "{imported}");
    assert_eq!(imported["agent"]["model"], "small", "{imported}");
    let id = &imported["agentId"];
    let saved = [
        ("user_message", "old prompt"),
        ("assistant_message", "old answer"),
    ];
    assert_eq!(messages(&mut client, id).await, said(&saved));
    let listed = client
        .request(list, "fetch_recent_provider_sessions_response")
        .await;
    assert_eq!(listed["entries"], json!([]), "{listed}");

    prompt(&mut client, id, "upgrade").await;
    wait_for_agent(&mut client, id, |agent| {
        agent["status"] == "idle" && agent["model"] == "large"
    })
    .await;
    assert_eq!(
        messages(&mut client, id).await[2..],
        said(&[
            ("user_message", "upgrade"),
            ("assistant_message", "You said upgrade")
        ])
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_agent_reads_a_missing_history_and_outlives_its_plugin() {
    let f = Fixture::new(true);
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let imported = client
        .request(
            json!({"type": "import_agent_request", "providerId": "example-acp",
                "providerHandleId": r#"plugin:{"version":1,"data":{"sessionId":"saved-1"}}"#,
                "cwd": f.cwd}),
            "status",
        )
        .await;
    let id = imported["agentId"].clone();
    drop(client);
    daemon.shutdown().await.unwrap();

    for entry in fs::read_dir(f.home.path()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("paseo.db") {
            fs::remove_file(path).unwrap();
        }
    }
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let saved = said(&[
        ("user_message", "old prompt"),
        ("assistant_message", "old answer"),
    ]);
    assert_eq!(messages(&mut client, &id).await, saved);
    let stored = agent(&mut client, &id).await;
    assert_eq!(stored["providerUnavailable"], Value::Null, "{stored}");
    assert!(stored["persistence"].is_object(), "{stored}");
    drop(client);
    daemon.shutdown().await.unwrap();

    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    config["plugins"]["acp-example"]["enabled"] = json!(false);
    config["agents"]["providers"]
        .as_object_mut()
        .unwrap()
        .remove("example-acp");
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let stored = wait_for_agent(&mut client, &id, |agent| {
        agent["providerUnavailable"] == true
    })
    .await;
    assert_eq!(stored["persistence"], Value::Null, "{stored}");
    assert_eq!(stored["capabilities"]["supportsStreaming"], false);
    let listed = client
        .request(
            json!({"type": "fetch_agents_request"}),
            "fetch_agents_response",
        )
        .await;
    assert_eq!(
        listed["entries"][0]["agent"]["providerUnavailable"], true,
        "{listed}"
    );
    assert_eq!(messages(&mut client, &id).await, saved);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_replaces_a_provider_that_upstream_has_only_as_a_plugin() {
    let f = Fixture::new(true);
    let plugin = f.home.path().join("acp-example/index.server.ts");
    fs::write(plugin, PLUGIN.replace("\"example-acp\",\n", "\"muse\",\n")).unwrap();
    let path = f.home.path().join("config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let providers = &mut config["agents"]["providers"];
    providers["muse"] = providers["example-acp"].clone();
    fs::write(&path, config.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let created = client
        .request(
            json!({"type": "create_agent_request", "config": {"provider": "muse", "cwd": f.cwd}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let agent = agent(&mut client, &created["agentId"]).await;
    let session = agent["persistence"]["sessionId"].as_str().unwrap();
    assert!(session.starts_with("plugin:"), "{agent}");
    drop(client);
    daemon.shutdown().await.unwrap();
}

/// A provider that speaks the protocol itself, and can go back to an earlier message.
const REVERTIBLE: &str = r#"
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
const root = "__ROOT__";
const load = () => existsSync(root + "/saved.json")
  ? JSON.parse(readFileSync(root + "/saved.json", "utf8")) : [];
const save = (turns) => writeFileSync(root + "/saved.json", JSON.stringify(turns));
export default function contribute(server) {
  server.registerProvider({
    id: "example-acp",
    label: "Revertible",
    async status() { return { available: true }; },
    async connect() {
      const listeners = new Set();
      const emit = (event) => { for (const listener of listeners) listener(event); };
      const capabilities = ["prompt.message", "session.archive", "session.unarchive",
        "session.persistence", "session.revert.conversation", "permission.tool_policy"];
      const say = (sessionId, turn, clientMessageId) => {
        const item = (item) => emit({ type: "timeline.item", sessionId, item });
        item({ type: "user_message", id: turn.id, text: turn.text, clientMessageId,
          revertToken: { turn: turn.id } });
        item({ type: "assistant_message", id: turn.id + "-reply", text: "You said " + turn.text });
      };
      return {
        version: 1,
        capabilities,
        async send(input) {
          appendFileSync(root + "/requests.jsonl",
            JSON.stringify({ method: input.type, params: input }) + "\n");
          const { requestId, sessionId } = input;
          if (input.type === "catalog") {
            emit({ type: "catalog", requestId, catalog: {
              models: [{ id: "small", label: "Small", isDefault: true }], modes: [] } });
          } else if (input.type === "session.open") {
            emit({ type: "session.opened", requestId, sessionId, cwd: input.config.cwd, capabilities,
              restoration: "core", ...(input.persistence ? { persistence: input.persistence } : {}) });
            emit({ type: "session.commands", sessionId, commands: [
              { name: "review", description: "Review" }, { name: "review", description: "Again" }] });
            if (input.history === "replay") {
              for (const turn of load()) {
                emit({ type: "session.turn", sessionId, turnId: turn.id, state: "started" });
                say(sessionId, turn);
                emit({ type: "session.turn", sessionId, turnId: turn.id, state: "completed" });
              }
            }
            emit({ type: "session.ready", requestId, sessionId });
          } else if (input.type === "session.prompt") {
            const { clientMessageId } = input.prompt;
            const turns = load();
            const turn = { id: "turn-" + Date.now(), text: input.prompt.input.content[0].text };
            save([...turns, turn]);
            // It saves a session once there is something in it.
            emit({ type: "session.persistence", sessionId, persistence: { version: 1, data: "saved" } });
            emit({ type: "session.prompt_result", sessionId, clientMessageId,
              result: { type: "turn", turnId: turn.id } });
            emit({ type: "session.turn", sessionId, turnId: turn.id, state: "started" });
            say(sessionId, { ...turn, id: "message-" + turn.id }, clientMessageId);
            save([...turns, { ...turn, id: "message-" + turn.id }]);
            if (turn.text === "five") {
              const added = { id: "added", text: "by the provider" };
              say(sessionId, added);
              save([...load(), added]);
            }
            emit({ type: "session.turn", sessionId, turnId: turn.id, state: "completed" });
          } else if (input.type === "session.revert") {
            const turns = load();
            save(turns.slice(0, turns.findIndex((turn) => turn.id === input.token.turn)));
            emit({ type: "request.completed", requestId });
          } else if (input.type === "session.close") {
            emit({ type: "session.closed", sessionId });
          } else {
            emit({ type: "request.completed", requestId });
          }
        },
        onEvent(listener) { listeners.add(listener); return () => listeners.delete(listener); },
        async close() { listeners.clear(); },
      };
    },
  });
  return () => {};
}
"#;

async fn rewind(client: &mut Client, id: &Value, message: &str) {
    let reply = client
        .request(
            json!({"type": "agent.rewind.request", "agentId": id, "messageId": message,
                "mode": "conversation"}),
            "agent.rewind.response",
        )
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
}

async fn say(client: &mut Client, id: &Value, text: &str) {
    let ack = client
        .request(
            json!({"type": "send_agent_message_request", "agentId": id, "text": text,
                "messageId": text}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(ack["accepted"], true, "{ack}");
    for _ in 0..100 {
        let said = messages(client, id).await;
        if said
            .last()
            .is_some_and(|(_, last)| *last == format!("You said {text}"))
        {
            wait_for_agent(client, id, |agent| agent["status"] == "idle").await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer to {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_rewinds_archives_and_lists_commands_for_a_draft() {
    let f = Fixture::new(true);
    let root = f.home.path().canonicalize().unwrap();
    let source = REVERTIBLE.replace("__ROOT__", root.to_str().unwrap());
    fs::write(root.join("acp-example/index.server.ts"), source).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;

    let mut draft = json!({"type": "list_commands_request", "agentId": "draft",
        "draftConfig": {"provider": "example-acp", "cwd": f.cwd}});
    let listed = client
        .request(draft.clone(), "list_commands_response")
        .await;
    assert_eq!(listed["commands"], json!([]), "{listed}");
    draft["draftConfig"]["model"] = json!("small");
    let listed = client.request(draft, "list_commands_response").await;
    assert_eq!(listed["commands"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["commands"][0]["name"], "review");
    let opened = f.requests("session.open").pop().unwrap();
    assert_eq!(opened["params"]["config"]["persist"], false);

    let created = client
        .request(
            json!({"type": "create_agent_request", "config": {
                "provider": "example-acp", "cwd": f.cwd, "toolPolicy": {"preapproved": [
                    {"kind": "mcp", "server": "docs", "tool": "search"},
                    {"kind": "tool", "name": "Read"}]}}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    let id = &created["agentId"];
    let opened = f.requests("session.open").pop().unwrap();
    assert_eq!(
        opened["params"]["config"]["toolPolicy"],
        json!({"preapproved": [{"kind": "mcp", "server": "docs", "tool": "search"}]})
    );
    for text in ["one", "two", "three"] {
        say(&mut client, id, text).await;
    }
    let capabilities = agent(&mut client, id).await["capabilities"].clone();
    assert_eq!(capabilities["supportsRewindConversation"], true);
    assert_ne!(capabilities["supportsRewindFiles"], true);

    // The session goes on after a rewind, and what it replays is not recorded again.
    rewind(&mut client, id, "three").await;
    let two = [
        ("user_message", "one"),
        ("assistant_message", "You said one"),
        ("user_message", "two"),
        ("assistant_message", "You said two"),
    ];
    assert_eq!(messages(&mut client, id).await, said(&two));
    say(&mut client, id, "four").await;
    drop(client);
    daemon.shutdown().await.unwrap();

    // The messages are still known after their session was opened again.
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let capabilities = agent(&mut client, id).await["capabilities"].clone();
    assert_eq!(capabilities["supportsRewindConversation"], true);
    rewind(&mut client, id, "two").await;
    assert_eq!(messages(&mut client, id).await, said(&two[..2]));
    prompt(&mut client, id, "five").await;
    for _ in 0..100 {
        if messages(&mut client, id).await.len() == 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    wait_for_agent(&mut client, id, |agent| agent["status"] == "idle").await;
    rewind(&mut client, id, "added").await;
    assert_eq!(messages(&mut client, id).await.len(), 4);
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(root.join("saved.json")).unwrap()).unwrap();
    let texts: Vec<_> = saved
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["text"])
        .collect();
    assert_eq!(texts, ["one", "five"]);

    let archived = client
        .request(
            json!({"type": "archive_agent_request", "agentId": id}),
            "agent_archived",
        )
        .await;
    assert_eq!(&archived["agentId"], id, "{archived}");
    let persistence = json!({"version": 1, "data": "saved"});
    let sent = f.requests("session.archive");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["persistence"], persistence);
    client
        .request(
            json!({"type": "refresh_agent_request", "agentId": id}),
            "status",
        )
        .await;
    let sent = f.requests("session.unarchive");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["persistence"], persistence);

    // A message brings an archived agent back, but only if it can take it.
    for behavior in ["interrupt", "queue"] {
        client
            .request(
                json!({"type": "archive_agent_request", "agentId": id}),
                "agent_archived",
            )
            .await;
        let mut message = json!({"type": "send_agent_message_request", "agentId": id,
            "text": "lost", "activeTurnBehavior": behavior});
        let away = f.cwd.with_extension("away");
        fs::rename(&f.cwd, &away).unwrap();
        let refused = client
            .request(message.clone(), "send_agent_message_response")
            .await;
        assert_eq!(refused["accepted"], false, "{refused}");
        assert!(agent(&mut client, id).await["archivedAt"].is_string());
        // Its provider hears of both.
        let archives = f.requests("session.archive").len();
        assert_eq!(archives, f.requests("session.unarchive").len() + 1);
        fs::rename(&away, &f.cwd).unwrap();
        message["text"] = json!(behavior);
        let taken = client.request(message, "send_agent_message_response").await;
        assert_eq!(taken["accepted"], true, "{taken}");
        let answer = format!("You said {behavior}");
        while messages(&mut client, id).await.last().unwrap().1 != answer {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        wait_for_agent(&mut client, id, |agent| agent["status"] == "idle").await;
        assert!(agent(&mut client, id).await["archivedAt"].is_null());
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}

const INSTALLATION: &str = r#"
import { runAcpProvider } from "@getpaseo/plugin/server/acp";
export default function contribute(server) {
  const provider = runAcpProvider({
    id: "example-acp",
    label: "Example ACP",
    command: ["example-acp", "--stdio"],
  });
  let version = "1.0";
  server.registerProvider({ ...provider, installation: {
    installUrl: "https://example.com/install",
    async inspect({ launch, signal }) {
      if (signal.aborted || !launch.args.includes("--stdio")) throw new Error("no launch");
      return launch.resolved ? { status: "installed", version } : { status: "not_installed" };
    },
    async checkForUpdates({ installedVersion }) {
      if (installedVersion === "2.0") return { status: "current" };
      return { status: "available", versions: ["2.0"] };
    },
    async update({ report }) {
      if (version === "2.0") throw new Error("Nothing to do");
      report({ type: "stdout", text: "Downloading\n" });
      report({ type: "unknown", text: "?" });
      await new Promise((done) => setTimeout(done, 20));
      report({ type: "message", text: "Installing\n" });
      version = "2.0";
      return { status: "succeeded", message: "Now 2.0" };
    },
  } });
  return () => {};
}
"#;

#[tokio::test]
async fn a_plugin_tells_of_the_installation_and_updates_its_provider() {
    let fixture = Fixture::new(true);
    let source = fixture.home.path().join("acp-example/index.server.ts");
    fs::write(source, INSTALLATION).unwrap();
    let daemon = start(fixture.home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, true).await;
    wait_for_plugin(&mut client).await;
    let ask = async |client: &mut Client, operation: &str| {
        let operation = format!("provider.installation.{operation}");
        let request = json!({"type": format!("{operation}.request"), "provider": "example-acp"});
        let response = format!("{operation}.response");
        client.request(request, &response).await
    };
    let reply = ask(&mut client, "inspect").await;
    let expected = json!({
        "installUrl": "https://example.com/install",
        "inspection": {"status": "installed", "version": "1.0"},
        "canUpdate": true,
    });
    assert_eq!(reply["installation"], expected, "{reply}");
    let reply = ask(&mut client, "check_updates").await;
    let expected = json!({"status": "available", "versions": ["2.0"]});
    assert_eq!(reply["updateCheck"], expected, "{reply}");

    for (status, message, output) in [
        (
            "succeeded",
            "Now 2.0",
            json!([{"type": "stdout", "text": "Downloading\n"},
                {"type": "message", "text": "Installing\n"}]),
        ),
        ("failed", "Nothing to do", json!([])),
    ] {
        let reply = ask(&mut client, "update").await;
        assert_eq!(reply["update"]["operation"]["status"], "running", "{reply}");
        let update = loop {
            let reply = ask(&mut client, "update.subscribe").await;
            if reply["update"]["operation"]["status"] != "running" {
                break reply["update"].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(update["operation"]["status"], status, "{update}");
        assert_eq!(update["operation"]["message"], message, "{update}");
        assert_eq!(update["output"], output, "{update}");
        // The version is read again after an update.
        let reply = ask(&mut client, "check_updates").await;
        assert_eq!(
            reply["updateCheck"],
            json!({"status": "current"}),
            "{reply}"
        );
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}

fn model_ids(entry: &Value) -> Vec<&str> {
    assert_eq!(entry["status"], "ready", "{entry}");
    let models = entry["models"].as_array().unwrap();
    models.iter().map(|m| m["id"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_on_demand_catalog_outlives_the_daemon_until_its_program_changes() {
    let f = Fixture::new(true);
    let listed = || f.requests("session/new").len();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let first = entry(&mut client, &f.cwd).await;
    assert_eq!(model_ids(&first), ["small", "large"]);
    // The host and every workspace share one catalogue.
    let other = f.home.path().join("acp-example");
    assert_eq!(entry(&mut client, &other).await["models"], first["models"]);
    assert_eq!(listed(), 1);
    drop(client);
    daemon.shutdown().await.unwrap();

    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let again = entry(&mut client, &f.cwd).await;
    assert_eq!(again["models"], first["models"]);
    assert_eq!(again["modes"], first["modes"]);
    assert_eq!(again["fetchedAt"], first["fetchedAt"]);
    assert_eq!(listed(), 1);
    client
        .request(
            json!({"type": "refresh_providers_snapshot_request", "cwd": f.cwd}),
            "refresh_providers_snapshot_response",
        )
        .await;
    assert_eq!(listed(), 2);
    drop(client);
    daemon.shutdown().await.unwrap();

    let agent = f.home.path().join("fake-acp");
    let source = fs::read_to_string(&agent).unwrap();
    fs::write(
        &agent,
        source.replace(r#""value": "large""#, r#""value": "huge""#),
    )
    .unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let updated = entry(&mut client, &f.cwd).await;
    assert_eq!(model_ids(&updated), ["small", "huge"]);
    assert_eq!(listed(), 3);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_share_the_models_of_their_catalog_key() {
    let f = Fixture::new(true);
    let source = PLUGIN
        .replace("runAcpProvider({", "{ ...runAcpProvider({")
        .replace(
            "  }));",
            "  }), getCatalogCacheKey: async (options) =>
    options.cwd?.endsWith(\"other\") ? \"other\" : \"common\" });",
        );
    fs::write(f.home.path().join("acp-example/index.server.ts"), source).unwrap();
    // Lists another model in the directory with its own key.
    let agent = f.home.path().join("fake-acp");
    let source = fs::read_to_string(&agent).unwrap().replace(
        r#"        result = {"sessionId": session, **state}"#,
        r#"        if params["cwd"].endswith("other"):
            state["configOptions"][0]["options"][1]["value"] = "local"
        result = {"sessionId": session, **state}"#,
    );
    fs::write(&agent, source).unwrap();
    let other = f.home.path().join("other");
    fs::create_dir_all(&other).unwrap();

    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    let common = entry(&mut client, &f.cwd).await;
    assert_eq!(model_ids(&common), ["small", "large"]);
    let own = entry(&mut client, &other).await;
    assert_eq!(model_ids(&own), ["small", "local"]);
    assert_eq!(f.requests("session/new").len(), 2);
    drop(client);
    daemon.shutdown().await.unwrap();
}
