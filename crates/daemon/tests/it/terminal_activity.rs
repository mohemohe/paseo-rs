//! What agents report from the terminals they run in, and who hears about it.

use std::path::Path;
use std::time::Duration;

use crate::workspace_rpc::{Client, offline, start};
use paseo_daemon::{
    AgentHookFiles, DaemonLaunchOptions, start_daemon_with_integrations_and_options,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The variables a shell in a terminal hands to the hooks of the agents it runs.
struct Reporter {
    terminal: String,
    token: String,
    url: String,
}

impl Reporter {
    async fn of_new_terminal(client: &mut Client, dir: &Path, workspace: &Value) -> Self {
        let script = "printf '%s\\n' \"$PASEO_TERMINAL_ID\" \"$PASEO_ACTIVITY_TOKEN\" \
                      \"$PASEO_TERMINAL_ACTIVITY_URL\" > env.tmp && mv env.tmp env; exec cat";
        let created = client
            .request(
                json!({"type":"create_terminal_request","cwd":dir,"workspaceId":workspace,
                    "name":"Agent","command":"/bin/sh","args":["-c",script]}),
                "create_terminal_response",
            )
            .await;
        assert_eq!(created["error"], Value::Null, "{created}");
        let path = dir.join("env");
        let text = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    return text;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the terminal's environment");
        let lines: Vec<_> = text.lines().map(str::to_owned).collect();
        let [terminal, token, url] = lines.try_into().unwrap();
        assert_eq!(created["terminal"]["id"], terminal);
        Self {
            terminal,
            token,
            url,
        }
    }

    async fn send(&self, token: &str, state: &str) -> u16 {
        let (host, path) = self
            .url
            .strip_prefix("http://")
            .and_then(|url| url.split_once('/'))
            .unwrap();
        let body = json!({"terminalId":self.terminal,"token":token,"state":state}).to_string();
        let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
        stream
            .write_all(
                format!(
                    "POST /{path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response.split(' ').nth(1).unwrap().parse().unwrap()
    }

    async fn report(&self, state: &str) {
        assert_eq!(self.send(&self.token, state).await, 204, "{state}");
    }
}

async fn workspace(client: &mut Client, dir: &Path) -> Value {
    client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir}}),
            "workspace.create.response",
        )
        .await["workspace"]["id"]
        .clone()
}

async fn status(client: &mut Client) -> Value {
    client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await["entries"][0]["status"]
        .clone()
}

async fn activity(client: &mut Client, workspace: &Value) -> Value {
    client
        .request(
            json!({"type":"list_terminals_request","workspaceId":workspace}),
            "list_terminals_response",
        )
        .await["terminals"][0]["activity"]
        .clone()
}

async fn heartbeat(client: &mut Client, terminal: Value, visible: bool) {
    client
        .send_session(json!({
            "type":"client_heartbeat","deviceType":"web","focusedAgentId":null,
            "focusedTerminalId":terminal,"lastActivityAt":"2099-01-01T00:00:00.000Z",
            "appVisible":visible
        }))
        .await;
}

#[tokio::test]
async fn reports_reach_the_terminal_its_workspace_and_subscribers() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = workspace(&mut client, &cwd).await;
    client
        .request(
            json!({"type":"session.events.set_subscription.request",
                "events":["terminal_attention_required"],"notifications":true}),
            "session.events.set_subscription.response",
        )
        .await;
    heartbeat(&mut client, Value::Null, true).await;
    let reporter = Reporter::of_new_terminal(&mut client, &cwd, &workspace).await;
    // A plain shell tells nothing.
    assert_eq!(activity(&mut client, &workspace).await, Value::Null);
    assert_eq!(reporter.send("wrong", "running").await, 403);
    assert_eq!(reporter.send(&reporter.token, "sleeping").await, 400);
    assert_eq!(status(&mut client).await, "done");

    reporter.report("running").await;
    assert_eq!(activity(&mut client, &workspace).await["state"], "working");
    assert_eq!(status(&mut client).await, "running");

    reporter.report("needs-input").await;
    let event = client.event("terminal_attention_required").await;
    assert_eq!(event["terminalId"], reporter.terminal, "{event}");
    assert_eq!(event["workspaceId"], workspace, "{event}");
    assert_eq!(event["reason"], "needs_input", "{event}");
    assert_eq!(event["title"], "Terminal needs input", "{event}");
    assert_eq!(event["shouldNotify"], true, "{event}");
    assert_eq!(status(&mut client).await, "needs_input");

    // Whoever looks at the terminal already knows.
    reporter.report("running").await;
    heartbeat(&mut client, json!(reporter.terminal), true).await;
    assert_eq!(status(&mut client).await, "running");
    reporter.report("idle").await;
    let event = client.event("terminal_attention_required").await;
    assert_eq!(event["reason"], "finished", "{event}");
    assert_eq!(event["shouldNotify"], false, "{event}");
    assert_eq!(status(&mut client).await, "attention");
    heartbeat(&mut client, json!(reporter.terminal), false).await;
    assert_eq!(status(&mut client).await, "attention");
    heartbeat(&mut client, json!(reporter.terminal), true).await;
    assert_eq!(status(&mut client).await, "done");
    assert_eq!(activity(&mut client, &workspace).await["state"], "idle");

    // Marking the workspace read covers its finished terminals.
    reporter.report("running").await;
    reporter.report("idle").await;
    assert_eq!(status(&mut client).await, "attention");
    client
        .request(
            json!({"type":"workspace.clear_attention.request","workspaceId":workspace}),
            "workspace.clear_attention.response",
        )
        .await;
    assert_eq!(status(&mut client).await, "done");

    // An agent interrupted from the keyboard may not report that it stopped.
    reporter.report("running").await;
    client
        .send_session(
            json!({"type":"terminal_input","terminalId":reporter.terminal,
            "message":{"type":"input","data":"\u{1b}"}}),
        )
        .await;
    assert_eq!(status(&mut client).await, "done");
    assert_eq!(activity(&mut client, &workspace).await, Value::Null);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_setting_installs_and_removes_the_agent_hooks() {
    let home = tempfile::tempdir().unwrap();
    let agents = tempfile::tempdir().unwrap();
    let files = AgentHookFiles::resolve(agents.path(), |_| None);
    std::fs::create_dir_all(files.claude.parent().unwrap()).unwrap();
    std::fs::write(&files.claude, r#"{"model":"opus"}"#).unwrap();
    let (config, integrations) = offline(home.path());
    let daemon = start_daemon_with_integrations_and_options(
        config,
        DaemonLaunchOptions {
            agent_hooks: Some(files.clone()),
            ..Default::default()
        },
        integrations,
    )
    .await
    .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    let claude =
        || -> Value { serde_json::from_slice(&std::fs::read(&files.claude).unwrap()).unwrap() };
    assert_eq!(claude(), json!({"model":"opus"}));
    for enabled in [true, false] {
        client
            .request(
                json!({"type":"set_daemon_config_request",
                    "config":{"enableTerminalAgentHooks":enabled}}),
                "set_daemon_config_response",
            )
            .await;
        assert_eq!(claude()["model"], "opus");
        assert_eq!(claude()["hooks"]["Stop"].is_array(), enabled);
        assert_eq!(files.opencode.exists(), enabled);
    }
    daemon.shutdown().await.unwrap();
}
