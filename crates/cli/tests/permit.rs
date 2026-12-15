#[path = "support/binary.rs"]
mod binary;

use std::{fs, time::Duration};

use paseo_daemon::{DaemonConfig, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

async fn cli(home: &TempDir, args: &[&str], status: i32) -> Value {
    let output = timeout(
        Duration::from_secs(20),
        Command::new(binary::paseo_rs())
            .arg("--home")
            .arg(home.path())
            .arg("--json")
            .args(args)
            .env_remove("PASEO_HOME")
            .env_remove("PASEO_HOST")
            .env_remove("PASEO_AGENT_ID")
            .env_remove("PASEO_WORKSPACE_ID")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
    serde_json::from_slice(if status == 0 {
        &output.stdout
    } else {
        &output.stderr
    })
    .unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
}

#[tokio::test]
async fn validates_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let deny = cli(&home, &["permit", "deny", "abc"], 1).await;
    assert_eq!(deny["error"]["code"], "MISSING_ARGUMENT");
    let allow = cli(&home, &["permit", "allow", "abc", "--input", "{"], 1).await;
    assert_eq!(allow["error"]["code"], "INVALID_JSON");
}

async fn permission_flow(verb: &str) {
    let fake = fake_claude::find().expect("fake Claude required");
    let home = tempfile::tempdir().unwrap();
    let record = home.path().join("record");
    let cwd = home.path().join("work");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(&record).unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake], "env":{"PASEO_FAKE_CLAUDE_SCRIPT":format!("permission-{verb}"),
        "PASEO_FAKE_CLAUDE_RECORD_DIR":record}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let limit = Duration::from_secs(8);
    let daemon = timeout(
        limit,
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let run = cli(
        &home,
        &["agent", "run", "--cwd", cwd.to_str().unwrap(), "run a tool"],
        0,
    )
    .await;
    assert_eq!(run["status"], "permission");
    let agent = run["agentId"].as_str().unwrap();
    let short = &agent[..7];
    let list = cli(&home, &["permit", "ls"], 0).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let p = &list[0];
    assert_eq!(p["agentId"], agent);
    assert_eq!(p["agentShortId"], short);
    assert!(p["description"].is_string());
    let id = p["id"].as_str().unwrap();
    let prefix = &id[..8];
    let missing = cli(&home, &["permit", verb, short, "missing"], 1).await;
    assert_eq!(missing["error"]["code"], "PERMISSION_NOT_FOUND");
    assert_eq!(
        missing["error"]["details"],
        format!("Available requests: {prefix}")
    );
    let (answer, result) = if verb == "allow" {
        (
            cli(
                &home,
                &[
                    "permit",
                    "allow",
                    short,
                    "--input",
                    r#"{"command":"echo ok"}"#,
                ],
                0,
            )
            .await,
            "allowed",
        )
    } else {
        (
            cli(
                &home,
                &["permit", "deny", short, prefix, "--message", "not today"],
                0,
            )
            .await,
            "denied",
        )
    };
    assert_eq!(
        answer,
        json!([{"agentId":agent,"agentShortId":short,"requestId":id,"name":p["name"],"result":result}])
    );
    assert_eq!(cli(&home, &["permit", "ls"], 0).await, json!([]));
    let empty = cli(&home, &["permit", verb, short, "--all"], 1).await;
    assert_eq!(empty["error"]["code"], "NO_PENDING_PERMISSIONS");
    let response = timeout(limit, async {
        loop {
            let log = fs::read_to_string(record.join("stdin.jsonl")).unwrap_or_default();
            for frame in log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            {
                if frame["response"]["request_id"] == "req-perm-0001" {
                    return frame["response"]["response"].clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    timeout(limit, daemon.shutdown()).await.unwrap().unwrap();
    assert_eq!(response["behavior"], verb);
    if verb == "deny" {
        assert_eq!(response["message"], "not today");
    } else {
        assert_eq!(response["updatedInput"]["command"], "echo ok");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_and_allow() {
    permission_flow("allow").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deny_with_message() {
    permission_flow("deny").await;
}

#[tokio::test]
async fn batch_sends_before_waiting_and_accepts_reversed_replies() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    fn session(message: Value) -> Message {
        Message::text(json!({"type":"session","message":message}).to_string())
    }

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    paseo_core::acquire_pid_lock(
        home.path(),
        Some(&listener.local_addr().unwrap().to_string()),
        Some(u64::from(std::process::id())),
    )
    .unwrap();
    let host = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let read =
            |frame: Message| serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap();
        assert_eq!(read(socket.next().await.unwrap().unwrap())["type"], "hello");
        socket
            .send(session(json!({"type":"status","payload":{
                "status":"server_info","serverId":"fake","hostname":"fake","version":"0.20.3"
            }})))
            .await
            .unwrap();
        let fetch = read(socket.next().await.unwrap().unwrap());
        let permissions = ["request-a", "request-b"].map(|id| {
            json!({
                "id":id,"provider":"claude","name":"Bash","kind":"tool"
            })
        });
        let agent = json!({
            "id":"agent-full", "provider":"claude", "cwd":"/repo", "model":null,
            "createdAt":"2026-01-01T00:00:00.000Z", "updatedAt":"2026-01-01T00:00:00.000Z",
            "lastUserMessageAt":null, "status":"running",
            "capabilities":{
                "supportsStreaming":true, "supportsSessionPersistence":true,
                "supportsDynamicModes":true, "supportsMcpServers":true,
                "supportsReasoningStream":true, "supportsToolInvocations":true
            },
            "currentModeId":null, "availableModes":[], "pendingPermissions":permissions,
            "persistence":null, "title":null
        });
        socket
            .send(session(json!({"type":"fetch_agent_response","payload":{
                "requestId":fetch["message"]["requestId"],"agent":agent,"error":null
            }})))
            .await
            .unwrap();
        let resolution = json!({"behavior":"deny","interrupt":true});
        for id in ["request-a", "request-b"] {
            let frame = read(socket.next().await.unwrap().unwrap());
            assert_eq!(
                frame["message"],
                json!({"type":"agent_permission_response",
                "agentId":"agent-full","requestId":id,"response":resolution})
            );
        }
        for (agent, id) in [
            ("other", "request-a"),
            ("agent-full", "request-b"),
            ("agent-full", "request-a"),
        ] {
            socket
                .send(session(
                    json!({"type":"agent_permission_resolved","payload":{
                        "agentId":agent,"requestId":id,"resolution":resolution
                    }}),
                ))
                .await
                .unwrap();
        }
        let _ = socket.next().await;
    };
    let command = cli(
        &home,
        &["permit", "deny", "agent", "--all", "--interrupt"],
        0,
    );
    let (_, items) = timeout(Duration::from_secs(8), async {
        tokio::join!(host, command)
    })
    .await
    .unwrap();
    assert_eq!(items[0]["requestId"], "request-a");
    assert_eq!(items[1]["requestId"], "request-b");
}
