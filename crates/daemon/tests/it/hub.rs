//! The relationship of a daemon with a Paseo Hub.
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::fake_hub::FakeHub;
use crate::workspace_rpc::{Client, start};

const CONNECT: &str = "hub.management.daemon.connect";
const STATUS: &str = "hub.management.daemon.get_status";
const DISCONNECT: &str = "hub.management.daemon.disconnect";
const UPDATE: &str = "hub.management.daemon.permissions.update";

async fn ask<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut Client<S>,
    kind: &str,
    mut message: Value,
) -> Value {
    message["type"] = json!(format!("{kind}.request"));
    client.request(message, &format!("{kind}.response")).await
}

async fn refused(client: &mut Client, kind: &str, mut message: Value) -> Value {
    message["type"] = json!(format!("{kind}.request"));
    client.request(message, "rpc_error").await
}

/// The status once the relationship is in `state`.
async fn until(client: &mut Client, state: &str) -> Value {
    for _ in 0..600 {
        let status = ask(client, STATUS, json!({})).await["status"].clone();
        if status["state"] == state {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the relationship is never {state}");
}

fn to(hub: &FakeHub, permissions: &[&str]) -> Value {
    json!({"hubUrl": format!("{}/", hub.origin()), "token": "enroll me",
        "permissions": permissions})
}

fn saved(home: &Path) -> Option<Value> {
    let text = std::fs::read(home.join("hub-relationship.json")).ok()?;
    Some(serde_json::from_slice(&text).unwrap())
}

async fn hello(
    socket: tokio_tungstenite::WebSocketStream<TcpStream>,
) -> (Client<TcpStream>, Value) {
    Client::hello(socket, "the hub".to_owned(), None, None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_gets_the_permissions_of_the_relationship_until_it_ends() {
    let mut hub = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let before = ask(&mut owner, STATUS, json!({})).await["status"].clone();
    let none = json!({"state":"not_connected","daemonId":null,"hubOrigin":null,"permissions":[],
        "connectedAt":null,"lastError":null});
    assert_eq!(before, none);

    let status = ask(&mut owner, CONNECT, to(&hub, &["hub.execute"])).await["status"].clone();
    assert_eq!(status["hubOrigin"], hub.origin());
    assert_eq!(status["permissions"], json!(["hub.execute"]));
    let id = status["daemonId"].as_str().unwrap().to_owned();
    let enrolled = hub.request().await;
    assert_eq!(enrolled["authorization"], "Bearer enroll me");
    let body = &enrolled["body"];
    assert_eq!(body["daemonId"], *id);
    assert_eq!(body["permissions"], json!(["hub.execute"]));
    assert!(
        body["daemonPublicKey"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    let secret = saved(home.path()).unwrap()["credential"]["secret"].clone();
    let secret = format!("Bearer {}", secret.as_str().unwrap());
    assert!(!enrolled.to_string().contains(&secret[7..]));

    let opened = hub.socket().await;
    assert_eq!(
        (opened.authorization, &opened.daemon_id),
        (secret.clone(), &id)
    );
    let (mut session, info) = hello(opened.socket).await;
    assert_eq!(info["permissions"], json!(["hub.execute"]));
    for feature in ["hubRelationship", "hubAgentRpc", "agentRequestReceipts"] {
        assert_eq!(info["features"][feature], true, "{feature}");
    }
    assert!(until(&mut owner, "connected").await["connectedAt"].is_string());
    let agents = json!({"type":"fetch_agents_request"});
    session.request(agents, "fetch_agents_response").await;
    for denied in [STATUS, UPDATE] {
        let denied = json!({"type": format!("{denied}.request")});
        let denied = session.request(denied, "rpc_error").await;
        assert_eq!(denied["code"], "access_denied", "{denied}");
    }
    let clients = json!({"type":"daemon.clients.list.request", "includeInternal": true});
    let clients = owner.request(clients, "daemon.clients.list.response").await;
    let mut clients = clients["sessions"].as_array().unwrap().iter();
    let shown = clients.find(|client| client["transport"] == "hub").unwrap();
    assert_eq!(shown["authMethod"], "hub", "{shown}");
    let again = refused(&mut owner, CONNECT, to(&hub, &[])).await;
    assert_eq!(again["error"], "This daemon already has a Hub relationship");

    let update = json!({"grant": ["daemon.read"], "revoke": ["hub.execute"]});
    let status = ask(&mut owner, UPDATE, update).await["status"].clone();
    assert_eq!(status["permissions"], json!(["daemon.read"]));
    let updated = hub.request().await;
    assert_eq!(updated["method"], "PATCH");
    assert_eq!(updated["path"], format!("/api/daemons/{id}"));
    assert_eq!(updated["authorization"], *secret);
    let info = session.event("status").await;
    assert_eq!(info["permissions"], json!(["daemon.read"]), "{info}");

    let gone = ask(&mut owner, DISCONNECT, json!({})).await;
    assert_eq!(gone["status"], none);
    assert!(gone.get("warning").is_none(), "{gone}");
    assert_eq!(hub.request().await["method"], "DELETE");
    assert_eq!(saved(home.path()), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_grants_a_hub_more_than_they_have() {
    let hub = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let tunnels = json!(["tunnel.manage", "workspace.read"]);
    let mut client = Client::connect(&daemon, Some(tunnels)).await;
    let wanted = to(&hub, &["workspace.read", "hub.execute"]);
    let denied = refused(&mut client, CONNECT, wanted).await;
    assert_eq!(denied["code"], "access_denied");
    assert_eq!(
        denied["error"],
        "Caller lacks permission to grant: hub.execute"
    );
    let url = json!({"hubUrl": "ftp://hub.example", "token": "t"});
    let invalid = refused(&mut client, CONNECT, url).await;
    assert_eq!(invalid["code"], "handler_error");
    assert_eq!(saved(home.path()), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_daemon_connects_again_until_the_hub_revokes_it() {
    let mut hub = FakeHub::start().await;
    hub.answers().introduces_itself = false;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    ask(&mut owner, CONNECT, to(&hub, &["hub.execute"])).await;
    let mut opened = hub.socket().await;
    // The daemon speaks first to a Hub that does not say hello.
    use futures_util::StreamExt as _;
    let info = opened.socket.next().await.unwrap().unwrap().into_text();
    assert!(info.unwrap().contains("server_info"));
    drop(opened);
    // A lost connection comes back.
    hub.socket().await;
    daemon.shutdown().await.unwrap();

    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let mut opened = hub.socket().await;
    until(&mut owner, "connected").await;
    hub.answers().connect = 503;
    let frame = |reason: &'static str| tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: 4403.into(),
        reason: reason.into(),
    };
    let mismatch = "daemon session permissions do not match enrollment";
    opened.socket.close(Some(frame(mismatch))).await.unwrap();
    let status = until(&mut owner, "reconnecting").await;
    let told = status["lastError"].as_str().unwrap();
    assert!(told.contains("hub permissions grant"), "{told}");
    hub.answers().connect = 401;
    let status = until(&mut owner, "revoked").await;
    assert_eq!(
        status["lastError"],
        "Hub rejected socket authentication (401)"
    );
    let record = saved(home.path()).unwrap();
    assert_eq!(record["state"], "revoked");
    assert_eq!(record.get("credential"), None);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enrollment_is_tried_again_unless_the_hub_rejects_it() {
    let mut hub = FakeHub::start().await;
    hub.answers().enroll = 500;
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let status = ask(&mut owner, CONNECT, to(&hub, &[])).await["status"].clone();
    assert_eq!(status["state"], "reconnecting");
    assert_eq!(status["lastError"], "Hub enrollment failed (500)");
    let elsewhere = json!({"hubUrl": "https://hub.example", "token": "t"});
    let elsewhere = refused(&mut owner, CONNECT, elsewhere).await;
    assert_eq!(
        elsewhere["error"],
        "A pending Hub enrollment already exists for a different Hub"
    );
    let first = hub.request().await;
    hub.answers().enroll = 201;
    let second = hub.request().await;
    assert_eq!(first["body"], second["body"]);
    let _opened = hub.socket().await;
    until(&mut owner, "connected").await;

    hub.answers().revoke = 500;
    let gone = ask(&mut owner, DISCONNECT, json!({})).await;
    assert_eq!(gone["status"]["state"], "not_connected");
    let warning = gone["warning"].as_str().unwrap();
    assert!(warning.contains("may remain pending"), "{warning}");
    hub.answers().enroll = 403;
    let rejected = refused(&mut owner, CONNECT, to(&hub, &[])).await;
    assert_eq!(rejected["error"], "Hub enrollment failed (403)");
    assert_eq!(saved(home.path()), None);
    until(&mut owner, "not_connected").await;
    daemon.shutdown().await.unwrap();
}

const RUN: &str = "hub.execution.agent.create";
const CHECK: &str = "hub.execution.agent.validate";
const CONTROL: &str = "hub.execution.control";

/// The agents of the daemon that belong to an execution.
fn executions(home: &Path) -> Vec<paseo_core::agent_storage::StoredAgentRecord> {
    let storage = paseo_core::agent_storage::AgentStorage::new(home.join("agents"));
    let mut records = storage.list_all().unwrap();
    records.retain(|record| record.owner.is_some());
    records
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_hub_runs_watches_and_archives_the_agent_of_an_execution() {
    let mut hub = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    let fake = crate::fake_claude::find().unwrap();
    let config = json!({"agents": {"providers": {"claude": {"command": [fake]}}}});
    std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["commit", "-q", "--allow-empty", "-m", "first"],
    ] {
        let mut git = std::process::Command::new("git");
        assert!(
            git.args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    }
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let request = json!({"executionId": "run-1", "provider": "claude", "cwd": repo,
        "model": "claude-sonnet-4-5", "prompt": "hello"});
    let denied = refused(&mut owner, RUN, request.clone()).await;
    assert!(
        denied["error"].as_str().unwrap().contains("Only a Hub"),
        "{denied}"
    );

    ask(&mut owner, CONNECT, to(&hub, &["hub.execute"])).await;
    let (mut session, _) = hello(hub.socket().await.socket).await;

    let mut wanted = json!({"provider": "claude"});
    let valid = ask(&mut session, CHECK, wanted.clone()).await;
    assert_eq!(
        (&valid["valid"], &valid["issues"]),
        (&json!(true), &json!([])),
        "{valid}"
    );
    wanted["model"] = json!("no-model");
    wanted["modeId"] = json!("no-mode");
    let invalid = ask(&mut session, CHECK, wanted).await;
    let paths = invalid["issues"].as_array().unwrap().iter();
    let paths: Vec<_> = paths.map(|issue| issue["path"].clone()).collect();
    assert_eq!(paths, [json!(["model"]), json!(["modeId"])], "{invalid}");
    assert_eq!(invalid["valid"], false);
    let unknown = ask(&mut session, CHECK, json!({"provider": "nobody"})).await;
    assert_eq!(
        unknown["issues"][0]["message"],
        "Provider 'nobody' is not configured"
    );

    for (field, value, error) in [
        ("prompt", json!(" "), "Hub agent prompt cannot be blank"),
        ("cwd", json!("repo"), "Hub agent cwd must be absolute"),
        (
            "mcpServers",
            json!({"paseo": {"type": "http", "url": "http://127.0.0.1:9"}}),
            "Hub execution MCP server name \"paseo\" is reserved by the daemon",
        ),
        (
            "toolPolicy",
            json!({"preapproved": [{"kind": "mcp", "server": "docs", "tool": "find"}]}),
            "Hub tool preapproval 'docs.find' requires MCP server 'docs' in the same create request",
        ),
        ("provider", json!("nobody"), "Unknown provider 'nobody'"),
    ] {
        let mut wrong = request.clone();
        wrong[field] = value;
        let failed = ask(&mut session, RUN, wrong).await;
        assert_eq!(failed["success"], false, "{failed}");
        assert_eq!(
            failed["error"],
            json!({"code": "create_failed", "message": error})
        );
        assert_eq!(executions(home.path()).len(), 0);
    }
    let mut wrong = request.clone();
    wrong["providerOptions"] = json!({"allowedTools": ["Read", 1], "extra": true});
    let refused = ask(&mut session, RUN, wrong).await;
    let reasons = [
        "Invalid input: expected string, received number",
        "Unrecognized key: \"extra\"",
    ];
    let message = format!(
        "Invalid providerOptions for 'claude': providerOptions.allowedTools[1]: {}; providerOptions: {}",
        reasons[0], reasons[1]
    );
    assert_eq!(
        refused["error"],
        json!({"code": "provider_options_invalid", "provider": "claude", "message": message,
        "issues": [
            {"path": ["allowedTools", 1], "message": reasons[0]},
            {"path": [], "message": reasons[1]},
        ]})
    );

    let mut first = request.clone();
    first["worktree"] = json!({"mode": "branch-off", "newBranch": "hub-run", "base": "main"});
    first["toolPolicy"] = json!({"preapproved": [{"kind": "tool", "name": "Read"}]});
    first["prompt"] = json!("Do what the Hub says.\nThis is the third run.");
    first["provider"] = json!("claude/claude-sonnet-4-5");
    first.as_object_mut().unwrap().remove("model");
    let created = ask(&mut session, RUN, first.clone()).await;
    assert_eq!(created["success"], true, "{created}");
    assert_eq!(created["toolPolicyApplied"], true);
    assert_eq!(created["executionId"], "run-1");
    assert_eq!(created["agent"]["provider"], "claude");
    assert_eq!(created["agent"]["model"], "claude-sonnet-4-5");
    assert_eq!(created["agent"]["title"], first["prompt"]);
    let id = created["agentId"].as_str().unwrap().to_owned();
    let worktree = std::path::PathBuf::from(created["agent"]["cwd"].as_str().unwrap());
    assert!(worktree.is_dir() && worktree != repo);
    let stored = executions(home.path()).remove(0);
    let policy = serde_json::to_value(stored.config.as_option().unwrap()).unwrap();
    assert_eq!(policy["toolPolicy"]["unmatched"], "deny", "{policy}");

    // The Hub sees what the agent does, and a retry gets the same agent.
    loop {
        let event = session.event("hub.execution.agent.stream").await;
        assert_eq!(
            (&event["executionId"], &event["agentId"]),
            (&json!("run-1"), &json!(id))
        );
        if event["event"]["type"] == "turn_completed" {
            break;
        }
    }
    let shown = session.event("hub.execution.agent.update").await;
    assert_eq!(
        (&shown["executionId"], &shown["agent"]["id"]),
        (&json!("run-1"), &json!(id))
    );
    assert_ne!(shown["agent"]["status"], "closed");
    let again = ask(&mut session, RUN, first).await;
    assert_eq!(
        (&again["agentId"], &again["toolPolicyApplied"]),
        (&json!(id), &json!(true))
    );
    assert_eq!(executions(home.path()).len(), 1);

    // Another connection starts with the agents that run.
    drop(session);
    let socket = hub.socket().await.socket;
    let capabilities = Some(json!({"explicit_event_subscriptions": true}));
    let (mut session, _) = Client::hello(socket, "the hub".to_owned(), None, capabilities).await;
    let running = session.event("hub.execution.agent.update").await;
    assert_eq!(running["agentId"], json!(id));

    // One that owns its subscriptions gets the events that it asks for.
    drop(session);
    let socket = hub.socket().await.socket;
    let capabilities = Some(json!({"owned_subscriptions": true}));
    let (mut session, _) = Client::hello(socket, "the hub".to_owned(), None, capabilities).await;
    let events = json!({"events": ["hub.execution.agent.update"]});
    let subscribed = ask(&mut session, "session.events.set_subscription", events).await;
    let running = session.event("hub.execution.agent.update").await;
    assert_eq!(running["subscriptionId"], subscribed["subscriptionId"]);
    assert_eq!(
        (&running["executionId"], &running["agentId"]),
        (&json!("run-1"), &json!(id))
    );

    let control =
        |execution: &str, action: &str| json!({"executionId": execution, "action": action});
    for (execution, action) in [
        ("run-1", "interrupt"),
        ("nothing", "interrupt"),
        ("run-1", "archive"),
        ("run-1", "archive"),
    ] {
        let done = ask(&mut session, CONTROL, control(execution, action)).await;
        assert_eq!(
            (&done["success"], &done["error"]),
            (&json!(true), &json!(null)),
            "{done}"
        );
    }
    assert!(!worktree.exists());
    while session.event("hub.execution.agent.update").await["agent"]["status"] != "closed" {}
    assert!(executions(home.path())[0].archived_at.as_option().is_some());
    let closed = ask(&mut session, RUN, request.clone()).await;
    assert_eq!(
        (&closed["agentId"], &closed["agent"]["status"]),
        (&json!(id), &json!("closed"))
    );
    let mut kinds = session.events.iter().map(|event| &event["type"]);
    assert!(kinds.all(|kind| kind != "hub.execution.agent.stream"));

    // Nothing remains of an execution whose Hub leaves while its agent starts.
    let worktrees = || {
        let mut git = std::process::Command::new("git");
        let listed = git.args(["worktree", "list"]).current_dir(&repo).output();
        String::from_utf8(listed.unwrap().stdout)
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(worktrees(), 1);
    let mut second = request;
    second["type"] = json!(format!("{RUN}.request"));
    second["requestId"] = json!("second");
    second["executionId"] = json!("run-2");
    second["worktree"] = json!({"mode": "branch-off", "newBranch": "hub-gone", "base": "main"});
    second["env"] = json!({"PASEO_FAKE_CLAUDE_SCRIPT": "initialize-delayed",
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS": "1500"});
    session.send_session(second).await;
    let eventually = async |done: &dyn Fn() -> bool| {
        for _ in 0..500 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    };
    assert!(eventually(&|| worktrees() == 2).await);
    ask(&mut owner, DISCONNECT, json!({"force": true})).await;
    assert!(eventually(&|| worktrees() == 1).await);
    let remaining = executions(home.path());
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, id);
    daemon.shutdown().await.unwrap();
}
