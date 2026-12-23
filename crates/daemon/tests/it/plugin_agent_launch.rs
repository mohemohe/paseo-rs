//! What plugins add to the launch of an agent.
#![cfg(unix)]
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const FIRST: &str = r#"
// NODE
export default function contribute(server) {
    server.addHook("agent.open.before", ({ request }) => {
        const { DROPPED, SHADOWED, ...env } = request.env;
        const { mcpServers: supported, appendSystemPrompt } = request.capabilities;
        const wrapped = request.title === "relative" ? "sh" : "/bin/sh";
        const script = '{ printf "%s\\n" "$@"; env; } > "$LAUNCH_LOG"; exec "$@"';
        return {
            ...request,
            env: { ...env, ADDED: String(supported && appendSystemPrompt) },
            appendSystemPrompt: [...(request.appendSystemPrompt ?? []), " From first. "],
            mcpServers: { notes: { type: "stdio", command: "notes" } },
            wrap: [wrapped, "-c", script, "box"],
        };
    });
    // A later handler that returns its own object keeps the wrap.
    server.addHook("agent.open.before", ({ request }) => {
        const { wrap, metadata, background, capabilities, ...rest } = request;
        if (!wrap) throw new Error("no wrap");
        return rest;
    });
    return () => {};
}
"#;

const SECOND: &str = r#"
export default function contribute(server) {
    server.addHook("agent.open.before", ({ request }) => {
        if (request.env.DROPPED || !request.env.ADDED) throw new Error("not in turn");
        if (Object.keys(request.mcpServers).length) throw new Error("another plugin's servers");
        const next = { ...request, appendSystemPrompt: [...request.appendSystemPrompt, "From second."] };
        if (request.title === "rewrap") next.wrap = ["/bin/other"];
        if (request.title === "move") next.cwd = "/";
        if (request.title === "servers") next.mcpServers = { notes: { type: "stdio", command: "x" } };
        return next;
    });
    return () => {};
}
"#;

const CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") in ("thread/start", "thread/resume"):
        json.dump(msg["params"], open(os.environ["LAUNCH_LOG"] + ".thread", "w"))
        result = {"thread": {"id": "thr-1"}}
    elif msg.get("method") in ("thread/loaded/list", "thread/backgroundTerminals/list"):
        result = {"data": []}
    elif msg.get("method") == "turn/start":
        turn = {"id": "turn-%s" % msg["id"], "status": "completed"}
        result = {"turn": turn}
    elif msg.get("method") == "config/read":
        result = {"config": {"developer_instructions": "Configured."}}
    else:
        result = {}
    if "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    if msg.get("method") == "turn/start":
        for event in ("turn/started", "turn/completed"):
            params = {"threadId": "thr-1", "turn": turn}
            print(json.dumps({"jsonrpc": "2.0", "method": event, "params": params}), flush=True)
"#;

async fn install(client: &mut Client, home: &Path, id: &str, code: &str) {
    let source = home.join(id);
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("paseo-plugin.json"),
        json!({"id": id, "requirements": {"paseo": ">=0.8.0"}}).to_string(),
    )
    .unwrap();
    fs::write(source.join("index.server.ts"), code).unwrap();
    let reply = client
        .request(
            json!({"type": "plugin.directory.install.request", "path": source}),
            "plugin.directory.install.response",
        )
        .await;
    assert_eq!(reply["plugin"]["status"], "running", "{reply}");
}

async fn plugins_change_the_launch(first: &str) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let codex = home.path().join("fake-codex");
    fs::write(&codex, CODEX).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let claude = fake_claude::find().unwrap();
    let config = json!({
        "version": 1,
        "pluginsEnabled": true,
        "agents": {"providers": {
            "claude": {"command": [claude], "env": {"SHADOWED": "provider"}},
            "codex": {"command": [codex], "env": {"SHADOWED": "provider"}},
        }}
    });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    install(&mut client, home.path(), "a-first", first).await;
    install(&mut client, home.path(), "b-second", SECOND).await;
    let log = home.path().join("launch.log");
    let request = |provider: &str, title: &str, servers: Value| {
        json!({
            "type": "agent.create.request",
            "config": {"provider": provider, "cwd": cwd.path(), "title": title,
                "systemPrompt": "Mine.", "mcpServers": servers},
            "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "stream", "LAUNCH_LOG": log, "DROPPED": "1",
                "SHADOWED": "agent"}
        })
    };

    for (provider, program) in [("claude", &claude), ("codex", &codex)] {
        let reply = client
            .request(
                request(provider, "agent", json!({})),
                "agent.create.response",
            )
            .await;
        let id = reply["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        let launched = fs::read_to_string(&log).unwrap();
        let has = |line: &str| launched.lines().any(|found| found == line);
        assert_eq!(launched.lines().next(), program.to_str(), "{launched}");
        assert!(has("ADDED=true"), "{launched}");
        assert!(has("SHADOWED=provider"), "{launched}");
        assert!(!launched.contains("DROPPED="), "{launched}");
        assert!(has(&format!("PASEO_AGENT_ID={id}")), "{launched}");
        assert!(launched.contains("\nPASEO_WORKSPACE_ID="), "{launched}");
        if provider == "claude" {
            assert!(
                launched.contains("--append-system-prompt\nMine.\n\nFrom first.\n\nFrom second.\n"),
                "{launched}"
            );
        } else {
            for resumed in [false, true] {
                if resumed {
                    let refresh = json!({"type": "refresh_agent_request", "agentId": id});
                    let reply = client.request(refresh, "status").await;
                    assert_eq!(reply["status"], "agent_refreshed", "{reply}");
                }
                let thread = fs::read(log.with_extension("log.thread")).unwrap();
                let thread: Value = serde_json::from_slice(&thread).unwrap();
                assert_eq!(thread["threadId"].is_string(), resumed, "{thread}");
                assert_eq!(
                    thread["developerInstructions"],
                    "Configured.\n\nMine.\n\nFrom first.\n\nFrom second."
                );
                assert_eq!(
                    thread["config"]["mcp_servers.notes"]["command"], "notes",
                    "{thread}"
                );
            }
            // The next message reaches a provider with what the plugin says now.
            let source = home.path().join("b-second/index.server.ts");
            let said = r#"request.reason === "refresh" ? "Changed." : "From second.""#;
            let changed = SECOND.replace(r#""From second.""#, said);
            for (code, restarts) in [
                (changed.clone(), true),
                (changed.clone() + "// The same", false),
                (SECOND.to_owned(), true),
            ] {
                let thread = log.with_extension("log.thread");
                fs::remove_file(&thread).unwrap();
                fs::write(&source, &code).unwrap();
                let reload = json!({"type": "plugin.reload.request", "pluginId": "b-second"});
                let reply = client.request(reload, "plugin.reload.response").await;
                assert_eq!(reply["plugin"]["status"], "running", "{reply}");
                let fetch = json!({"type": "fetch_agent_request", "agentId": id});
                while client.request(fetch.clone(), "fetch_agent_response").await["agent"]["status"]
                    == "running"
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let message = json!({"type": "send_agent_message_request", "agentId": id,
                    "text": "go on"});
                client.request(message, "send_agent_message_response").await;
                assert_eq!(thread.exists(), restarts, "{code}");
                if restarts {
                    let thread: Value =
                        serde_json::from_slice(&fs::read(&thread).unwrap()).unwrap();
                    let instructions = thread["developerInstructions"].as_str().unwrap();
                    assert_eq!(instructions.contains("Changed."), code.contains("Changed."));
                } else {
                    fs::write(&thread, "").unwrap();
                }
            }
        }
        fs::remove_file(&log).unwrap();
    }

    let notes = json!({"notes": {"type": "stdio", "command": "mine"}});
    for (title, servers, expected) in [
        (
            "relative",
            json!({}),
            "Plugin a-first agent.open.before failed: wrap executable must be an absolute path",
        ),
        (
            "rewrap",
            json!({}),
            "Plugin b-second agent.open.before failed: agent.open.before hooks cannot change a wrap an earlier hook selected",
        ),
        (
            "move",
            json!({}),
            "agent.open.before hooks can only change env, tools, mcpServers, appendSystemPrompt, and wrap",
        ),
        (
            "servers",
            json!({}),
            "MCP server notes from plugin b-second collides with plugin a-first",
        ),
        (
            "saved",
            notes,
            "MCP server 'notes' from plugin a-first collides with agent saved configuration",
        ),
    ] {
        for provider in ["claude", "codex"] {
            let reply = client
                .request(
                    request(provider, title, servers.clone()),
                    "agent.create.response",
                )
                .await;
            let error = reply["error"].as_str().unwrap_or_default();
            assert!(error.contains(expected), "{title}: {reply}");
            assert!(!log.exists(), "{title} still launched {provider}");
        }
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_change_the_launch_of_an_agent() {
    plugins_change_the_launch(FIRST).await;
}

#[tokio::test]
async fn node_plugins_change_the_launch_of_an_agent() {
    let node = "import { existsSync } from \"node:fs\";\nexistsSync(\".\");";
    plugins_change_the_launch(&FIRST.replace("// NODE", node)).await;
}

#[tokio::test]
async fn history_is_read_where_a_plugin_moved_it() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let claude = fake_claude::find().unwrap();
    let config = json!({
        "version": 1,
        "pluginsEnabled": true,
        "agents": {"providers": {"claude": {
            "command": [claude],
            "env": {"CLAUDE_CONFIG_DIR": home.path().join("claude")},
        }}}
    });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let moved = home.path().join("moved");
    let code = r#"
export default function contribute(server) {
    server.addHook("agent.open.before", ({ request }) => {
        const folder = request.purpose === "history" ? "MOVED/history" : "MOVED";
        return { ...request, env: { ...request.env, CLAUDE_CONFIG_DIR: folder } };
    });
    return () => {};
}
"#
    .replace("MOVED", moved.to_str().unwrap());
    install(&mut client, home.path(), "mover", &code).await;
    let create = json!({
        "type": "agent.create.request", "initialPrompt": "first",
        "config": {"provider": "claude", "cwd": cwd.path()},
        "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "stream"}
    });
    let reply = client.request(create, "agent.create.response").await;
    let id = reply["agent"]["id"].clone();
    let timeline = json!({"type": "fetch_agent_timeline_request", "agentId": id,
        "direction": "tail", "projection": "projected"});
    let fetch = json!({"type": "fetch_agent_request", "agentId": id});
    let mut prompt = None;
    while prompt.is_none() {
        let page = client
            .request(timeline.clone(), "fetch_agent_timeline_response")
            .await;
        let agent = client.request(fetch.clone(), "fetch_agent_response").await["agent"].clone();
        let entries = page["entries"].as_array().unwrap();
        let sent = entries
            .iter()
            .find(|entry| entry["item"]["type"] == "user_message");
        if agent["status"] == "idle"
            && let Some(session) = agent["persistence"]["sessionId"].as_str()
        {
            prompt = sent.map(|sent| (sent["item"]["messageId"].clone(), session.to_owned()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (message, session) = prompt.unwrap();
    // Somebody went on with the conversation in the CLI.
    let transcript = [
        json!({"type": "user", "cwd": cwd.path(), "sessionId": session, "uuid": message,
            "message": {"role": "user", "content": "first"}}),
        json!({"type": "assistant", "uuid": "reply", "message": {"id": "msg-1",
            "role": "assistant", "content": [{"type": "text", "text": "done"}]}}),
        json!({"type": "user", "uuid": "next", "timestamp": "2025-01-01T00:00:00.000Z",
            "message": {"role": "user", "content": "from the CLI"}}),
    ];
    let folder = paseo_agent::claude_project_dir(&moved, cwd.path());
    fs::create_dir_all(&folder).unwrap();
    let lines = transcript.map(|line| line.to_string() + "\n");
    fs::write(folder.join(format!("{session}.jsonl")), lines.concat()).unwrap();
    let refresh = json!({"type": "refresh_agent_request", "agentId": id});
    let reply = client.request(refresh, "status").await;
    assert_eq!(reply["status"], "agent_refreshed", "{reply}");
    let page = client
        .request(timeline.clone(), "fetch_agent_timeline_response")
        .await;
    let shows_all = |page: &Value| {
        let shown = page["entries"].as_array().unwrap().iter();
        let mut texts = shown.map(|entry| entry["item"]["text"].as_str());
        texts.any(|text| text == Some("from the CLI"))
    };
    assert!(shows_all(&page), "{page}");
    let archive = json!({"type": "archive_agent_request", "agentId": id});
    client.request(archive, "agent_archived").await;
    drop(client);
    daemon.shutdown().await.unwrap();

    // Without a timeline of its own, an agent that does not run shows what the provider has.
    for name in ["paseo.db", "paseo.db-wal", "paseo.db-shm"] {
        let _ = fs::remove_file(home.path().join(name));
    }
    fs::create_dir(moved.join("history")).unwrap();
    fs::rename(moved.join("projects"), moved.join("history/projects")).unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
    let mut page = Value::Null;
    for _ in 0..100 {
        page = client
            .request(timeline.clone(), "fetch_agent_timeline_response")
            .await;
        if shows_all(&page) {
            break;
        }
        // The plugin is still starting.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(shows_all(&page), "{page}");
    drop(client);
    daemon.shutdown().await.unwrap();
}
