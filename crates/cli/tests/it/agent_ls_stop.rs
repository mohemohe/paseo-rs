use crate::{binary, fake_claude};
use std::{collections::BTreeSet, fs, path::Path, process::Stdio, time::Duration};

use paseo_client::{ClientIdentity, DaemonClient};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::ClientType;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

const TIMEOUT: Duration = Duration::from_secs(10);

async fn setup(script: &str) -> (TempDir, DaemonHandle) {
    let fake = fake_claude::find().expect("fake Claude is required for agent ls/stop tests");
    let home = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake], "env":{"PASEO_FAKE_CLAUDE_SCRIPT":script}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = timeout(
        TIMEOUT,
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    (home, daemon)
}

async fn cli(home: &Path, args: &[&str], exit: i32) -> Value {
    let output = timeout(
        Duration::from_secs(20),
        Command::new(binary::paseo_rs())
            .arg("--home")
            .arg(home)
            .arg("--json")
            .args(args)
            .current_dir(home)
            .env_remove("PASEO_HOME")
            .env_remove("PASEO_HOST")
            .env_remove("PASEO_AGENT_ID")
            .env_remove("PASEO_WORKSPACE_ID")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| panic!("timeout: {args:?}"))
    .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    serde_json::from_slice(if exit == 0 {
        &output.stdout
    } else {
        &output.stderr
    })
    .unwrap_or_else(|_| panic!("{args:?}: {output:?}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ls_across_directories_with_filters_and_archive() {
    let (home, daemon) = setup("stream").await;
    let h = home.path();
    let other = tempfile::tempdir().unwrap();
    let run = cli(
        h,
        &[
            "agent",
            "run",
            "hello",
            "--cwd",
            other.path().to_str().unwrap(),
            "--label",
            "team=a=b",
            "--thinking",
            "high",
            "--wait-timeout",
            "10s",
        ],
        0,
    )
    .await;
    let id = run["agentId"].as_str().unwrap();
    let rows = cli(h, &["agent", "ls"], 0).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["shortId"], &id[..7]);
    assert_eq!(row["labels"], json!({"team":"a=b"}));
    assert_eq!(row["background"], false);
    assert_eq!(row["backgroundWork"], json!({"count": 0}));
    assert_eq!(row.get("archivedAt"), Some(&Value::Null));
    assert_eq!(
        row.as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "id",
            "shortId",
            "name",
            "provider",
            "thinking",
            "status",
            "cwd",
            "created",
            "createdAt",
            "updatedAt",
            "lastUserMessageAt",
            "archivedAt",
            "background",
            "backgroundWork",
            "labels",
            "waitingOn",
            "workspaceId"
        ])
    );
    let filtered = cli(
        h,
        &[
            "ls",
            "--label",
            "team=old",
            "--label",
            "team=a=b",
            "--thinking",
            " high ",
        ],
        0,
    )
    .await;
    assert_eq!(filtered[0]["id"], id);
    assert_eq!(cli(h, &["ls", "--label", "team=other"], 0).await, json!([]));
    assert_eq!(cli(h, &["ls", "--thinking", "low"], 0).await, json!([]));

    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        h,
        TIMEOUT,
        &ClientIdentity::new(ClientType::Cli, "agent-ls-test", "0", "agent-ls-client"),
    )
    .await
    .unwrap();
    let archived = client.archive_agent(id).await.unwrap();
    client.close().await;
    assert_eq!(cli(h, &["ls"], 0).await, json!([]));
    assert_eq!(cli(h, &["ls", "-g"], 0).await, json!([]));
    let all = cli(h, &["agent", "ls", "--all"], 0).await;
    assert_eq!(all[0]["id"], id);
    assert_eq!(all[0]["archivedAt"], archived.archived_at);
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cwd_then_all() {
    let (home, daemon) = setup("interrupt").await;
    let h = home.path().canonicalize().unwrap();
    let mut ids = Vec::new();
    for path in ["project/sub", "project-other"] {
        let dir = h.join(path);
        fs::create_dir_all(&dir).unwrap();
        let run = cli(
            &h,
            &[
                "run",
                "long task",
                "--no-wait",
                "--cwd",
                dir.to_str().unwrap(),
            ],
            0,
        )
        .await;
        ids.push(run["agentId"].as_str().unwrap().to_owned());
    }
    timeout(TIMEOUT, async {
        loop {
            let rows = cli(&h, &["ls"], 0).await;
            let rows = rows.as_array().unwrap();
            if rows.len() == 2 && rows.iter().all(|row| row["status"] == "running") {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both agents should be running");
    let cwd = h.join("project");
    let stopped = cli(
        &h,
        &["agent", "stop", &ids[1], "--cwd", cwd.to_str().unwrap()],
        0,
    )
    .await;
    assert_eq!(stopped, json!({"stoppedCount":1,"agentIds":[ids[0]]}));
    // Cancellation can be acknowledged before the new status is visible in the directory.
    timeout(TIMEOUT, async {
        loop {
            let rows = cli(&h, &["ls"], 0).await;
            if rows
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == ids[0] && row["status"] != "running")
            {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the first turn should have stopped");
    let stopped = cli(&h, &["stop", "--all", "--cwd", cwd.to_str().unwrap()], 0).await;
    assert_eq!(stopped, json!({"stoppedCount":1,"agentIds":[ids[1]]}));
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_list_and_stop_options() {
    let (home, daemon) = setup("stream").await;
    let h = home.path();
    assert_eq!(
        cli(h, &["agent", "stop"], 1).await["error"],
        json!({
            "code":"MISSING_ARGUMENT",
            "message":"Agent ID required unless --all or --cwd is specified",
            "details":"Usage: paseo agent stop <id> | --all | --cwd <path>"
        })
    );
    assert_eq!(
        cli(h, &["stop", "unknown"], 1).await["error"]["code"],
        "AGENT_NOT_FOUND"
    );
    assert_eq!(
        cli(h, &["ls", "--label", " =x"], 1).await["error"],
        json!({
            "code":"INVALID_LABEL",
            "message":"Invalid label format:  =x",
            "details":"Labels must include a non-empty key in key=value format"
        })
    );
    assert_eq!(
        cli(h, &["agent", "ls", "--thinking", ""], 1).await["error"],
        json!({"code":"LIST_AGENTS_FAILED","message":"Failed to list agents: [object Object]"})
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
