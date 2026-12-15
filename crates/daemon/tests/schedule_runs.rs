#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use std::{process::Command, time::Duration};

use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use workspace_rpc::{Client, start};

struct Fixture {
    home: TempDir,
    cwd: TempDir,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new() -> Option<Self> {
        Self::with_script("stream").await
    }

    async fn with_script(script: &str) -> Option<Self> {
        let fake = fake_claude::find()
            .inspect_err(|error| eprintln!("skipping schedule_runs: {error}"))
            .ok()?;
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.json"),
            json!({"agents":{"providers":{"claude":{
                "command":[fake],"env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
            }}}})
            .to_string(),
        )
        .unwrap();
        let daemon = start(home.path()).await;
        let client = Client::connect(&daemon, None).await;
        Some(Self {
            home,
            cwd,
            daemon,
            client,
        })
    }

    async fn schedule(&mut self, op: &str, mut request: Value) -> Value {
        request["type"] = json!(format!("schedule/{op}"));
        let mut reply = self
            .client
            .request(request, &format!("schedule/{op}/response"))
            .await;
        assert_eq!(reply["error"], Value::Null, "{reply}");
        reply["schedule"].take()
    }

    async fn new_agent(&mut self, config: Value, immediate: bool) -> Value {
        let record = self
            .schedule(
                "create",
                json!({
                    "target":{"type":"new-agent","config":config},
                    "prompt":"Write a report", "runOnCreate":immediate,
                    "cadence":{"type":"every","everyMs":86400000}
                }),
            )
            .await;
        json!({"scheduleId":record["id"]})
    }

    async fn prompts(&mut self, id: &Value) -> Vec<String> {
        let response = self
            .client
            .request(
                json!({
                    "type":"fetch_agent_timeline_request","agentId":id,
                    "direction":"tail","projection":"projected"
                }),
                "fetch_agent_timeline_response",
            )
            .await;
        response["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| &entry["item"])
            .filter(|item| item["type"] == "user_message")
            .map(|item| item["text"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn archived(&mut self, id: &Value) -> bool {
        let reply = self
            .client
            .request(
                json!({
                    "type":"workspace.archive.list.request","workspaceId":id,"limit":1
                }),
                "workspace.archive.list.response",
            )
            .await;
        reply["workspaces"][0]["workspaceId"] == *id
    }
}

fn succeeded(record: &Value) -> &Value {
    let run = record["runs"].as_array().unwrap().last().unwrap();
    assert_eq!(run["status"], "succeeded", "{record}");
    assert_eq!(run["output"], "Hello world", "{record}");
    assert!(run["agentId"].is_string());
    assert!(run["error"].is_null());
    run
}

#[tokio::test]
async fn run_on_create_records_ids_and_archives_by_default() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let key = f
        .new_agent(json!({"provider":"claude","cwd":f.cwd.path()}), true)
        .await;
    let record = timeout(Duration::from_secs(10), async {
        loop {
            let record = f.schedule("inspect", key.clone()).await;
            if record["runs"][0]["endedAt"].is_string() {
                break record;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("scheduled run did not finish");
    let run = succeeded(&record);
    assert!(run["workspaceId"].is_string());
    assert!(f.archived(&run["workspaceId"]).await);
    assert_eq!(f.prompts(&run["agentId"]).await, ["Write a report"]);
    let once = f.schedule("run-once", key).await;
    assert_eq!(once["runs"].as_array().unwrap().len(), 2);
    let second = succeeded(&once);
    assert_ne!(second["agentId"], run["agentId"]);
    assert_ne!(second["workspaceId"], run["workspaceId"]);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_directory_completes_but_unsupported_provider_only_fails_the_run() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let key = f
        .new_agent(
            json!({"provider":"claude","cwd":f.cwd.path().join("gone")}),
            false,
        )
        .await;
    let record = f.schedule("run-once", key).await;
    assert_eq!(record["status"], "completed", "{record}");
    assert_eq!(record["runs"][0]["status"], "failed");
    assert!(record["nextRunAt"].is_null());
    let key = f
        .new_agent(json!({"provider":"codex","cwd":f.cwd.path()}), false)
        .await;
    let record = f.schedule("run-once", key).await;
    assert_eq!(record["status"], "active", "{record}");
    assert_eq!(record["runs"][0]["status"], "failed");
    assert!(
        record["runs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("codex")
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn creation_failure_archives_even_when_retention_was_requested() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let key = f
        .new_agent(
            json!({
                "provider":"claude","cwd":f.cwd.path(),"modeId":"invalid","archiveOnFinish":false
            }),
            false,
        )
        .await;
    let record = f.schedule("run-once", key).await;
    let run = &record["runs"][0];
    assert_eq!(run["status"], "failed", "{record}");
    assert!(run["agentId"].is_null());
    assert!(run["workspaceId"].is_string());
    assert!(run["error"].as_str().unwrap().contains("invalid"));
    assert!(f.archived(&run["workspaceId"]).await);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn permission_wait_fails_and_a_busy_agent_cannot_be_steered() {
    let Some(mut f) = Fixture::with_script("permission-allow").await else {
        return;
    };
    let key = f
        .new_agent(
            json!({
                "provider":"claude","cwd":f.cwd.path(),"archiveOnFinish":false
            }),
            false,
        )
        .await;
    let record = f.schedule("run-once", key).await;
    let run = &record["runs"][0];
    assert_eq!(run["status"], "failed", "{record}");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("waiting for permission")
    );
    assert!(!f.archived(&run["workspaceId"]).await);
    let schedule = f
        .schedule(
            "create",
            json!({
                "target":{"type":"agent","agentId":run["agentId"]},"prompt":"Another report",
                "runOnCreate":false,"cadence":{"type":"every","everyMs":86400000}
            }),
        )
        .await;
    let next = f
        .schedule("run-once", json!({"scheduleId":schedule["id"]}))
        .await;
    assert_eq!(next["runs"][0]["status"], "failed", "{next}");
    assert!(
        next["runs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("already has an active run")
    );
    assert_eq!(f.prompts(&run["agentId"]).await, ["Write a report"]);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn existing_agent_gets_one_schedule_envelope_and_archive_completes_schedule() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let log = f.home.path().join("record");
    let created = f
        .client
        .request(
            json!({
                "type":"agent.create.request","config":{"provider":"claude","cwd":f.cwd.path()},
                "env":{"PASEO_FAKE_CLAUDE_RECORD_DIR":log}
            }),
            "agent.create.response",
        )
        .await;
    let agent = &created["agent"]["id"];
    assert!(agent.is_string(), "{created}");
    let schedule = f
        .schedule(
            "create",
            json!({
                "target":{"type":"agent","agentId":agent},"prompt":"Report 🌏","name":"Daily",
                "runOnCreate":false,"cadence":{"type":"every","everyMs":86400000}
            }),
        )
        .await;
    let key = json!({"scheduleId":schedule["id"]});
    let record = f.schedule("run-once", key.clone()).await;
    let run = succeeded(&record);
    assert_eq!(&run["agentId"], agent);
    let prompts = f.prompts(agent).await;
    assert_eq!(prompts.len(), 1);
    let body = format!(
        "Schedule \"Daily\" fired (id={}, run={}).\nReport 🌏",
        record["id"].as_str().unwrap(),
        run["id"].as_str().unwrap()
    );
    let id = prompts[0]
        .strip_prefix(&format!(
            "{body}\n\n<paseo-message kind=\"schedule\" message-id=\""
        ))
        .and_then(|tail| {
            tail.strip_suffix(&format!("\" length=\"{}\"/>", body.encode_utf16().count()))
        })
        .unwrap_or_else(|| panic!("{prompts:?}"));
    Uuid::parse_str(id).unwrap();
    let frames = std::fs::read_to_string(log.join("stdin.jsonl")).unwrap();
    let delivered: Vec<_> = frames
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["type"] == "user")
        .map(|frame| frame["message"]["content"][0]["text"].clone())
        .collect();
    assert_eq!(delivered, [json!(prompts[0])]);
    f.schedule("pause", key.clone()).await;
    f.client
        .request(
            json!({"type":"archive_agent_request","agentId":agent}),
            "agent_archived",
        )
        .await;
    assert_eq!(f.schedule("inspect", key).await["status"], "completed");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn worktree_agent_keeps_workspace_and_schedule_labels_when_requested() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    for args in [
        &["init", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(f.cwd.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let key = f
        .new_agent(
            json!({
                "provider":"claude","cwd":f.cwd.path(),"title":"Scheduled report",
                "isolation":"worktree","archiveOnFinish":false
            }),
            false,
        )
        .await;
    let record = f.schedule("run-once", key).await;
    let run = succeeded(&record);
    assert!(!f.archived(&run["workspaceId"]).await);
    let reply = f
        .client
        .request(
            json!({"type":"fetch_agent_request","agentId":run["agentId"]}),
            "fetch_agent_response",
        )
        .await;
    let agent = &reply["agent"];
    assert_eq!(agent["workspaceId"], run["workspaceId"]);
    assert_eq!(agent["title"], "Scheduled report");
    assert_eq!(agent["labels"]["paseo.schedule-id"], record["id"]);
    assert_eq!(agent["labels"]["paseo.schedule-run"], run["id"]);
    let cwd = std::path::Path::new(agent["cwd"].as_str().unwrap());
    assert!(cwd.join(".git").is_file(), "{agent}");
    f.daemon.shutdown().await.unwrap();
}
