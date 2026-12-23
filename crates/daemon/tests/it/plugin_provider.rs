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
const AGENT: &str = r#"#!/usr/bin/env python3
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

struct Fixture {
    home: TempDir,
    cwd: PathBuf,
}

impl Fixture {
    fn new(installed: bool) -> Self {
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

    fn requests(&self, method: &str) -> Vec<Value> {
        fs::read_to_string(self.home.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request["method"] == method)
            .collect()
    }
}

async fn wait_for_plugin(client: &mut Client) {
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
