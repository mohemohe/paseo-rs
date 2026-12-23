//! Plugins that follow and change what the daemon creates, runs and archives.
use crate::{
    fake_claude,
    workspace_rpc::{Client, start},
};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command, time::Duration};
use tempfile::TempDir;

const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({ name: "inspect", input: z.string(), output: z.string() });
export default function contribute(server) {
    const events = [];
    const note = (name, value, { account, origin } = {}) => {
        events.push({ name, caller: account?.id, permissions: account?.permissions, origin, ...value });
    };
    server.handle(inspect, (_input, { account, origin }) =>
        JSON.stringify([...events, { name: "inspect", caller: account.id, origin }]));
    for (const name of [
        "workspace.create.after", "workspace.archive.after", "agent.create.after",
        "agent.close.after", "agent.archive.after", "agent.turn.before", "agent.turn.after",
        "agent.permission.after",
    ]) server.addHook(name, (event, context) => note(name, event, context));
    server.on("agent.turn_ended", event => note("legacy", { timeline: event.timeline }));
    server.addHook("workspace.create.before", ({ request }, context) => {
        if (request.title === "refuse") throw new Error("no workspace");
        if (request.title === "sandbox") return { ...request, wrap: ["/bin/box"] };
        if (request.title !== "original") return;
        note("workspace.create.before", { request }, context);
        const { metadata, ...rest } = request;
        return { ...rest, title: "changed" };
    });
    server.before("agent.create", ({ request }, context) => {
        note("agent.create.before", { request }, context);
        if (request.config.title === "move")
            return { ...request, config: { ...request.config, cwd: "/" } };
        return {
            config: { ...request.config, title: "hooked" },
            env: { ...request.env, PASEO_FAKE_CLAUDE_SCRIPT: "permission-allow" },
            metadata: { ...request.metadata, from: "plugin" },
        };
    });
    const launch = name => server.addHook(name, ({ request }) => {
        note(name, { request });
        if (request.command?.includes("refused")) throw new Error("not here");
        // A plain shell instead of the user's own.
        if (request.source === "worktree")
            return { ...request, wrap: ["/bin/sh", "-c", "exec /bin/sh"] };
        return {
            ...request,
            env: { ...request.env, HOOKED: "yes" },
            wrap: ["/usr/bin/env", "WRAPPED=box"],
        };
    });
    launch("terminal.create.before");
    launch("command.run.before");
    // Leaving the wrap out must not undo it.
    server.addHook("terminal.create.before", ({ request }) => {
        const { wrap, ...rest } = request;
        return { ...rest, env: { ...rest.env, LATER: "too" } };
    });
    return () => {};
}
"#;

struct Fixture {
    _home: TempDir,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new(source: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let config = json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {"claude": {"command": [fake_claude::find().unwrap()]}}}
        });
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let plugin = home.path().join("lifecycle-test");
        fs::create_dir(&plugin).unwrap();
        fs::write(
            plugin.join("paseo-plugin.json"),
            r#"{"id":"lifecycle-test","requirements":{"paseo":">=0.8.0"}}"#,
        )
        .unwrap();
        fs::write(plugin.join("index.server.ts"), source).unwrap();
        let daemon = start(home.path()).await;
        let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
        let reply = client
            .request(
                json!({"type":"plugin.directory.install.request","path":plugin}),
                "plugin.directory.install.response",
            )
            .await;
        assert_eq!(reply["plugin"]["status"], "running", "{reply}");
        Self {
            _home: home,
            daemon,
            client,
        }
    }

    async fn events(&mut self) -> Vec<Value> {
        let reply = self
            .client
            .request(
                json!({"type":"plugin.rpc.invoke.request","pluginId":"lifecycle-test",
                       "method":"inspect","input":""}),
                "plugin.rpc.invoke.response",
            )
            .await;
        serde_json::from_str(reply["output"].as_str().unwrap()).unwrap()
    }

    /// The plugin's record of the hook once it ran.
    async fn event(&mut self, name: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let events = self.events().await;
                if let Some(event) = events.iter().rfind(|event| event["name"] == name) {
                    return event.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name} never ran"))
    }

    async fn workspace(&mut self, source: Value, title: &str) -> Value {
        self.client
            .request(
                json!({"type":"workspace.create.request","source":source,"title":title,
                       "metadata":{"kept":true},"subscribe":false}),
                "workspace.create.response",
            )
            .await
    }

    async fn archive(&mut self, workspace: &Value) -> Value {
        self.client
            .request(
                json!({"type":"archive_workspace_request","workspaceId":workspace["id"]}),
                "archive_workspace_response",
            )
            .await
    }

    async fn shutdown(self) {
        drop(self.client);
        self.daemon.shutdown().await.unwrap();
    }
}

fn in_node(source: &str) -> String {
    format!("import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{source}")
}

async fn follows_workspaces_and_agents(source: &str) {
    let mut f = Fixture::new(source).await;
    let dir = tempfile::tempdir().unwrap();
    let place = json!({"kind":"directory","path":dir.path()});

    for (title, error) in [
        (
            "refuse",
            "Plugin lifecycle-test workspace.create.before failed: no workspace",
        ),
        (
            "sandbox",
            "Plugin lifecycle-test workspace.create.before failed: \
             workspace.create.before does not support wrap",
        ),
    ] {
        let refused = f.workspace(place.clone(), title).await;
        assert_eq!(refused["error"], error, "{refused}");
    }
    let created = f.workspace(place, "original").await;
    let workspace = &created["workspace"];
    assert_eq!(workspace["title"], "changed", "{created}");
    let before = f.event("workspace.create.before").await;
    assert_eq!(before["request"]["title"], "original");
    assert!(before["request"].get("requestId").is_none(), "{before}");
    let after = f.event("workspace.create.after").await;
    assert_eq!(after["workspace"]["id"], workspace["id"]);
    assert_eq!(after["workspace"]["name"], "changed");
    // Leaving the metadata out of the answer keeps it.
    assert_eq!(after["workspace"]["metadata"]["kept"], true, "{after}");

    let agent = |title: &str| {
        json!({
            "type":"agent.create.request", "workspaceId":workspace["id"],
            "config":{"provider":"claude","cwd":dir.path(),"title":title}
        })
    };
    let refused = f
        .client
        .request(agent("move"), "agent.create.response")
        .await;
    assert_eq!(
        refused["error"],
        "Plugin lifecycle-test agent.create.before failed: \
         agent.create.before hooks cannot change the workspace directory",
        "{refused}"
    );
    let created = f
        .client
        .request(agent("first"), "agent.create.response")
        .await;
    assert_eq!(created["agent"]["title"], "hooked", "{created}");
    let id = created["agent"]["id"].clone();
    let before = f.event("agent.create.before").await;
    assert_eq!(before["request"]["workspaceId"], workspace["id"]);
    assert_eq!(before["request"]["metadata"], json!({}));
    let after = f.event("agent.create.after").await;
    assert_eq!(after["agent"]["id"], id);
    assert_eq!(after["agent"]["metadata"]["from"], "plugin", "{after}");

    let sent = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"run a tool"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    // Only the environment the plugin added makes the agent ask.
    let request = loop {
        let stream = f.client.event("agent_stream").await;
        if stream["event"]["type"] == "permission_requested" {
            break stream["event"]["request"]["id"].clone();
        }
    };
    assert_eq!(f.event("agent.turn.before").await["agent"]["id"], id);
    f.client
        .send_session(
            json!({"type":"agent_permission_response","agentId":id,"requestId":request,
                   "response":{"behavior":"allow"}}),
        )
        .await;
    let answered = f.event("agent.permission.after").await;
    assert_eq!(answered["requestId"], request, "{answered}");
    assert_eq!(answered["resolution"]["behavior"], "allow", "{answered}");
    let ended = f.event("agent.turn.after").await;
    assert_eq!(ended["outcome"], json!({"kind":"completed"}), "{ended}");
    assert_eq!(f.event("legacy").await["timeline"], json!([]));

    f.client
        .request(
            json!({"type":"archive_agent_request","agentId":id}),
            "agent_archived",
        )
        .await;
    let archived = f.event("agent.archive.after").await;
    assert_eq!(archived["agent"]["id"], id);
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let reply = f.archive(workspace).await;
    assert!(reply["error"].is_null(), "{reply}");
    let archived = f.event("workspace.archive.after").await;
    assert!(
        archived["workspace"]["archivedAt"].is_string(),
        "{archived}"
    );

    // The connected owner caused all of it, through the same session.
    let events = f.events().await;
    let origin = &events.last().unwrap()["origin"];
    assert_eq!(origin["transport"], "direct");
    assert!(origin["sessionId"].is_string(), "{origin}");
    for event in events.iter().filter(|event| event["name"] != "legacy") {
        assert_eq!(event["caller"], "owner", "{event}");
        assert_eq!(&event["origin"], origin, "{event}");
    }

    // Each happened once, in this order.
    let order: Vec<_> = events
        .iter()
        .map(|event| event["name"].as_str().unwrap().to_owned())
        .filter(|name| name.ends_with(".after"))
        .collect();
    assert_eq!(
        order,
        [
            "workspace.create.after",
            "agent.create.after",
            "agent.permission.after",
            "agent.turn.after",
            "agent.close.after",
            "agent.archive.after",
            "workspace.archive.after",
        ]
    );
    f.shutdown().await;
}

#[tokio::test]
async fn an_interrupted_turn_ends_for_the_one_who_started_it() {
    let source = SOURCE.replace("permission-allow", "interrupt");
    let mut f = Fixture::new(&source).await;
    let dir = tempfile::tempdir().unwrap();
    let created = f
        .client
        .request(
            json!({"type":"agent.create.request",
                   "config":{"provider":"claude","cwd":dir.path(),"title":"first"}}),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap().to_owned();
    let first = json!({"type":"send_agent_message_request","agentId":id,"text":"first",
                       "messageId":"m1","sourceAgentId":"sender"});
    let second = json!({"type":"send_agent_message_request","agentId":id,"text":"second",
                        "messageId":"m2","activeTurnBehavior":"interrupt"});
    for message in [first, second] {
        let sent = f
            .client
            .request(message, "send_agent_message_response")
            .await;
        assert_eq!(sent["accepted"], true, "{sent}");
        f.event("agent.turn.before").await;
    }
    f.event("agent.turn.after").await;
    let events = f.events().await;
    let ended = events
        .iter()
        .find(|event| event["name"] == "agent.turn.after")
        .unwrap();
    assert_eq!(ended["outcome"]["kind"], "canceled", "{ended}");
    assert_eq!(ended["origin"]["agentId"], "sender", "{ended}");
    f.shutdown().await;
}

/// What the plugin sees when the agent creates a workspace.
async fn create_with_tool(f: &mut Fixture, agent: &str, title: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let reply = crate::mcp_http::post(
        f.daemon.local_addr(),
        &format!("?callerAgentId={agent}"),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"create_workspace",
            "arguments":{"isolation":"local","path":dir.path(),"title":title}}}),
    )
    .await;
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let after = f.event("workspace.create.after").await;
    assert_eq!(after["workspace"]["name"], title, "{after}");
    after
}

#[tokio::test]
async fn plugins_see_the_agent_that_uses_a_tool() {
    let mut f = Fixture::new(SOURCE).await;
    let dir = tempfile::tempdir().unwrap();
    let created = f
        .client
        .request(
            json!({"type":"agent.create.request",
                   "config":{"provider":"claude","cwd":dir.path(),"title":"first"}}),
            "agent.create.response",
        )
        .await;
    let id = created["agent"]["id"].as_str().unwrap().to_owned();
    // Outside a turn the agent works for nobody.
    let after = create_with_tool(&mut f, &id, "idle").await;
    assert_eq!(after["caller"], "system", "{after}");
    assert_eq!(after["origin"], json!({"agentId":id}), "{after}");

    // A queued message keeps its sender, also for what the agent does in its turn.
    let sent = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":id,"text":"run a tool",
                   "messageId":"m1","activeTurnBehavior":"queue"}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    let turn = f.event("agent.turn.before").await;
    assert_eq!(turn["caller"], "owner", "{turn}");
    let after = create_with_tool(&mut f, &id, "busy").await;
    assert_eq!(after["caller"], "owner", "{after}");
    let mut origin = turn["origin"].clone();
    origin["agentId"] = json!(id);
    assert_eq!(after["origin"], origin, "{after}");

    // A client can act for the agent as well.
    let dir = tempfile::tempdir().unwrap();
    f.client
        .request(
            json!({"type":"workspace.create.request","title":"original","subscribe":false,
                   "callerAgentId":id,"source":{"kind":"directory","path":dir.path()}}),
            "workspace.create.response",
        )
        .await;
    let before = f.event("workspace.create.before").await;
    assert_eq!(before["caller"], "owner", "{before}");
    assert_eq!(before["origin"], origin, "{before}");

    let other = f
        .client
        .request(
            json!({"type":"agent.create.request",
                   "config":{"provider":"claude","cwd":dir.path(),"title":"second"}}),
            "agent.create.response",
        )
        .await;
    let other = other["agent"]["id"].as_str().unwrap();
    let sent = f
        .client
        .request(
            json!({"type":"send_agent_message_request","agentId":other,"text":"run a tool",
                   "messageId":"m2","sourceAgentId":id}),
            "send_agent_message_response",
        )
        .await;
    assert_eq!(sent["accepted"], true, "{sent}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.event("agent.turn.before").await["origin"] != origin {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the turn names the agent that sent the message");
    f.shutdown().await;
}

#[tokio::test]
async fn plugins_follow_workspaces_and_agents() {
    follows_workspaces_and_agents(SOURCE).await;
}

#[tokio::test]
async fn node_plugins_follow_workspaces_and_agents() {
    follows_workspaces_and_agents(&in_node(SOURCE)).await;
}

#[cfg(unix)]
async fn written(path: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match fs::read_to_string(path) {
                Ok(text) if text.ends_with('\n') => return text,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} was never written", path.display()))
}

#[cfg(unix)]
#[tokio::test]
async fn plugins_wrap_terminals() {
    wraps_terminals(SOURCE).await;
}

#[cfg(unix)]
#[tokio::test]
async fn node_plugins_wrap_terminals() {
    wraps_terminals(&in_node(SOURCE)).await;
}

#[cfg(unix)]
async fn wraps_terminals(source: &str) {
    let mut f = Fixture::new(source).await;
    let dir = tempfile::tempdir().unwrap();
    let created = f
        .workspace(json!({"kind":"directory","path":dir.path()}), "terminals")
        .await;
    let workspace = created["workspace"]["id"].clone();
    let terminal = |command: &str| {
        json!({"type":"create_terminal_request","cwd":dir.path(),"workspaceId":workspace,
               "command":command,"args":["-c","echo $HOOKED-$WRAPPED-$LATER > out"]})
    };
    let refused = f
        .client
        .request(terminal("refused"), "create_terminal_response")
        .await;
    assert_eq!(
        refused["error"],
        "Plugin lifecycle-test terminal.create.before failed: not here"
    );
    let created = f
        .client
        .request(terminal("/bin/sh"), "create_terminal_response")
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    assert_eq!(written(&dir.path().join("out")).await, "yes-box-too\n");
    let seen = f.event("terminal.create.before").await;
    assert_eq!(seen["request"]["source"], "client", "{seen}");
    assert_eq!(seen["request"]["env"], json!({}), "{seen}");
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn plugins_wrap_setup_and_teardown_commands() {
    let mut f = Fixture::new(SOURCE).await;
    let repo = tempfile::tempdir().unwrap();
    let configure = |setup: &str, teardown: &str| {
        let config = json!({"worktree":{"setup":[setup],"teardown":[teardown]}});
        fs::write(repo.path().join("paseo.json"), config.to_string()).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
            &["add", "."],
            &["commit", "--allow-empty", "-m", "config"],
        ] {
            let output = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    };
    let source = |slug: &str| json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":slug});
    let line =
        |name: &str| format!("echo $HOOKED-$WRAPPED-$PASEO_BRANCH_NAME > $PASEO_ROOT_PATH/{name}");
    configure(&line("setup"), &line("teardown"));
    let created = f.workspace(source("topic"), "worktree").await;
    assert_eq!(
        written(&repo.path().join("setup")).await,
        "yes-box-topic\n",
        "{created}"
    );
    let reply = f.archive(&created["workspace"]).await;
    assert_eq!(reply["removedDirectory"], true, "{reply}");
    assert_eq!(
        written(&repo.path().join("teardown")).await,
        "yes-box-topic\n"
    );
    assert_eq!(
        f.event("command.run.before").await["request"]["purpose"],
        "teardown"
    );

    // A refused command does not run, and a refused teardown keeps the directory.
    configure("touch ran-refused", "touch torn-refused");
    let created = f.workspace(source("refused"), "worktree").await;
    let path = created["workspace"]["workspaceDirectory"].as_str().unwrap();
    let snapshot = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = f
                .client
                .request(
                    json!({"type":"workspace_setup_status_request",
                           "workspaceId":created["workspace"]["id"]}),
                    "workspace_setup_status_response",
                )
                .await;
            if status["snapshot"]["status"] == "failed" {
                return status["snapshot"].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        snapshot["error"],
        "Worktree setup command refused: touch ran-refused\n\
         Plugin lifecycle-test command.run.before failed: not here"
    );
    let reply = f.archive(&created["workspace"]).await;
    assert_eq!(reply["removedDirectory"], false, "{reply}");
    assert!(Path::new(path).is_dir());
    assert!(!Path::new(path).join("ran-refused").exists());
    assert!(!Path::new(path).join("torn-refused").exists());
    f.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn worktrees_open_their_terminals_after_setup() {
    let mut f = Fixture::new(SOURCE).await;
    let repo = tempfile::tempdir().unwrap();
    // Setup itself names the terminal.
    let config = json!({"worktree":{
        "setup":["echo ready > prepared; sed -i.bak s/placeholder/dev/g paseo.json"],
        "terminals":[{"name":"placeholder","command":"cat prepared > $PASEO_ROOT_PATH/typed"}]
    }});
    fs::write(repo.path().join("paseo.json"), config.to_string()).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let created = f
        .workspace(
            json!({"kind":"worktree","cwd":repo.path(),"worktreeSlug":"topic"}),
            "worktree",
        )
        .await;
    let workspace = &created["workspace"];
    assert_eq!(written(&repo.path().join("typed")).await, "ready\n");
    let seen = f.event("terminal.create.before").await["request"].clone();
    assert_eq!(seen["source"], "worktree", "{seen}");
    assert_eq!(seen["name"], "dev", "{seen}");
    assert_eq!(
        seen["input"], "cat prepared > $PASEO_ROOT_PATH/typed",
        "{seen}"
    );
    assert_eq!(seen["env"]["PASEO_BRANCH_NAME"], "topic", "{seen}");

    // Later terminals in the worktree know it too.
    let opened = f
        .client
        .request(
            json!({"type":"create_terminal_request","cwd":workspace["workspaceDirectory"],
                   "workspaceId":workspace["id"],"command":"/bin/sh",
                   "args":["-c","echo $PASEO_BRANCH_NAME > $PASEO_ROOT_PATH/later"]}),
            "create_terminal_response",
        )
        .await;
    assert_eq!(opened["error"], Value::Null, "{opened}");
    assert_eq!(written(&repo.path().join("later")).await, "topic\n");
    f.shutdown().await;
}
