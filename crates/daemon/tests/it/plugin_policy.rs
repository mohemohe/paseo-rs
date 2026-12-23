//! Plugins that decide an agent's permission requests, messages and launches.
use crate::{fake_claude, workspace_rpc::Client};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use std::fs;
use tempfile::TempDir;

const SOURCE: &str = r#"
export default function contribute(server) {
    server.addHook("agent.permission.before", ({ agent, request }) => {
        if (request.name !== "Bash") throw new Error("unexpected request");
        switch (agent.title) {
            case "allow": return { type: "allow" };
            case "deny": return { type: "deny", message: "not here" };
            case "pass": return { type: "passthrough" };
            case "slow": return new Promise(() => {});
            case "invalid": return { type: "allow", extra: true };
        }
    });
    server.addHook("agent.permission.before", ({ agent }) => {
        if (agent.title === "deny") return { type: "allow" };
    });
    server.addHook("agent.message.before", ({ request }) => {
        if (request.text.includes("throw")) throw new Error("policy broke");
        if (request.text.includes("blocked")) return {
            type: "deny",
            message: ` ${request.source}/${request.activeTurnBehavior}/${request.agent.provider} `,
        };
        if (request.text.includes("silent")) return { type: "deny" };
        return { type: "allow" };
    });
    server.addHook("agent.open.before", ({ request }) => {
        if (request.title === "no-open") throw new Error("not today");
    });
    return () => {};
}
"#;

struct Fixture {
    home: TempDir,
    cwd: TempDir,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new(source: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let config = json!({
            "version": 1,
            "pluginsEnabled": true,
            "agents": {"providers": {
                "claude": {"command": [fake_claude::find().unwrap()]},
                "other": {"extends": "acp", "label": "Other", "command": ["/bin/cat"]},
            }}
        });
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let plugin = home.path().join("policy-test");
        fs::create_dir(&plugin).unwrap();
        fs::write(
            plugin.join("paseo-plugin.json"),
            r#"{"id":"policy-test","requirements":{"paseo":">=0.8.0"}}"#,
        )
        .unwrap();
        fs::write(plugin.join("index.server.ts"), source).unwrap();
        let daemon = crate::workspace_rpc::start(home.path()).await;
        let (mut client, _) = Client::connect_with_options(&daemon, None, false).await;
        let reply = client
            .request(
                json!({"type":"plugin.directory.install.request","path":plugin}),
                "plugin.directory.install.response",
            )
            .await;
        assert_eq!(reply["plugin"]["status"], "running", "{reply}");
        Self {
            home,
            cwd: tempfile::tempdir().unwrap(),
            daemon,
            client,
        }
    }

    async fn create(&mut self, title: &str, script: &str, prompt: Option<&str>) -> Value {
        let mut request = json!({
            "type":"agent.create.request",
            "config":{"provider":"claude","cwd":self.cwd.path(),"title":title},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
        });
        if let Some(prompt) = prompt {
            request["initialPrompt"] = json!(prompt);
        }
        self.client.request(request, "agent.create.response").await
    }

    async fn send(&mut self, id: &str, fields: Value) -> Value {
        let mut request = json!({"type":"send_agent_message_request","agentId":id});
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        self.client
            .request(request, "send_agent_message_response")
            .await
    }

    /// The permission request a person sees, or the event that ends the turn.
    async fn outcome(&mut self, id: &str) -> String {
        loop {
            let stream = self.client.event("agent_stream").await;
            let kind = stream["event"]["type"].as_str().unwrap();
            if stream["agentId"] == id
                && (kind == "permission_requested"
                    || matches!(kind, "turn_completed" | "turn_failed" | "turn_canceled"))
            {
                return kind.to_owned();
            }
        }
    }

    async fn require(&mut self) {
        let reply = self
            .client
            .request(
                json!({"type":"plugin.set_required.request","pluginId":"policy-test","required":true}),
                "plugin.set_required.response",
            )
            .await;
        assert_eq!(reply["error"], Value::Null, "{reply}");
    }

    async fn shutdown(self) {
        drop(self.client);
        self.daemon.shutdown().await.unwrap();
        drop(self.home);
    }
}

fn agent_id(created: &Value) -> String {
    assert!(created["error"].is_null(), "{created}");
    created["agent"]["id"].as_str().unwrap().to_owned()
}

async fn answers_permissions(source: &str) {
    let mut f = Fixture::new(source).await;
    for (title, script, outcome) in [
        ("allow", "permission-allow", "turn_completed"),
        ("deny", "permission-deny", "turn_failed"),
        ("pass", "permission-allow", "permission_requested"),
        ("invalid", "permission-allow", "permission_requested"),
    ] {
        let id = agent_id(&f.create(title, script, None).await);
        let sent = f.send(&id, json!({"text":"run a tool"})).await;
        assert_eq!(sent["accepted"], true, "{sent}");
        assert_eq!(f.outcome(&id).await, outcome, "{title}");
    }
    f.shutdown().await;
}

#[tokio::test]
async fn plugins_answer_permission_requests() {
    answers_permissions(SOURCE).await;
}

#[tokio::test]
async fn node_plugins_answer_permission_requests() {
    let source = SOURCE.replacen(
        "export default",
        "import { existsSync } from \"node:fs\";\nexistsSync(\".\");\nexport default",
        1,
    );
    answers_permissions(&source).await;
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_plugin() {
    let mut f = Fixture::new(SOURCE).await;
    let id = agent_id(&f.create("slow", "permission-cancel", None).await);
    let sent = f.send(&id, json!({"text":"run a tool"})).await;
    assert_eq!(sent["accepted"], true, "{sent}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let started = std::time::Instant::now();
    let canceled = f
        .client
        .request(
            json!({"type":"cancel_agent_request","agentId":id}),
            "cancel_agent_response",
        )
        .await;
    assert_eq!(canceled["error"], Value::Null, "{canceled}");
    // The canceled request never reaches a person.
    assert_eq!(f.outcome(&id).await, "turn_canceled");
    assert!(started.elapsed().as_secs() < 10);
    f.shutdown().await;
}

#[tokio::test]
async fn plugins_refuse_messages() {
    let mut f = Fixture::new(SOURCE).await;
    let refused = f.create("agent", "stream", Some("blocked")).await;
    assert_eq!(refused["error"], "user/undefined/claude", "{refused}");
    assert!(refused["agent"].is_null(), "{refused}");

    let id = agent_id(&f.create("agent", "stream", Some("fine")).await);
    assert_eq!(f.outcome(&id).await, "turn_completed");
    for (fields, error) in [
        (json!({"text":"blocked"}), "user/interrupt/claude"),
        (
            json!({"text":"blocked","messageId":"m1","activeTurnBehavior":"steer"}),
            "user/steer/claude",
        ),
        (
            json!({"text":"blocked","messageId":"m2","activeTurnBehavior":"queue"}),
            "queue/queue/claude",
        ),
        (json!({"text":"silent"}), "Message blocked by policy"),
    ] {
        let sent = f.send(&id, fields).await;
        assert_eq!(sent["accepted"], false, "{sent}");
        assert_eq!(sent["error"], error, "{sent}");
    }
    // A plugin nobody requires cannot stop a message by failing.
    let sent = f.send(&id, json!({"text":"throw"})).await;
    assert_eq!(sent["accepted"], true, "{sent}");
    assert_eq!(f.outcome(&id).await, "turn_completed");
    f.require().await;
    let sent = f.send(&id, json!({"text":"throw"})).await;
    assert_eq!(sent["accepted"], false, "{sent}");
    assert_eq!(sent["error"], "Required message policy hook failed");
    f.shutdown().await;
}

#[tokio::test]
async fn a_failing_open_hook_fails_the_launch() {
    let mut f = Fixture::new(SOURCE).await;
    let created = f.create("no-open", "stream", None).await;
    let error = created["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Plugin policy-test agent.open.before failed: not today"),
        "{created}"
    );
    agent_id(&f.create("open", "stream", None).await);
    // The same goes for the other providers.
    let request = json!({
        "type":"agent.create.request",
        "config":{"provider":"other","cwd":f.cwd.path(),"title":"no-open"},
    });
    let created = f.client.request(request, "agent.create.response").await;
    let error = created["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Plugin policy-test agent.open.before failed: not today"),
        "{created}"
    );
    f.shutdown().await;
}
