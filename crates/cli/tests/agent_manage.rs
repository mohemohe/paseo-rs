#[path = "support/binary.rs"]
mod binary;

use std::{collections::BTreeSet, fs, path::Path, process::Stdio, time::Duration};

use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

const TIMEOUT: Duration = Duration::from_secs(10);

async fn setup(script: &str) -> (TempDir, DaemonHandle) {
    let fake = fake_claude::find().expect("fake Claude is required for agent management tests");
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
async fn inspect_modes_and_update() {
    let (home, daemon) = setup("stream").await;
    let h = home.path();
    let run = cli(h, &["run", "hello", "--wait-timeout", "10s"], 0).await;
    let id = run["agentId"].as_str().unwrap();
    let short = &id[..7];
    let agent = cli(h, &["agent", "inspect", short], 0).await;
    assert_eq!(
        agent
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "Id",
            "Name",
            "Provider",
            "Model",
            "Thinking",
            "Status",
            "Archived",
            "ArchivedAt",
            "Mode",
            "Cwd",
            "CreatedAt",
            "UpdatedAt",
            "LastUsage",
            "Capabilities",
            "AvailableModes",
            "PendingPermissions",
            "Worktree",
            "ParentAgentId"
        ])
    );
    assert_eq!(agent["Id"], id);
    assert_eq!(agent["Provider"], "claude");
    assert_eq!(agent["Archived"], false);
    assert_eq!(agent["PendingPermissions"], json!([]));
    let modes = cli(h, &["agent", "mode", "--list", short], 0).await;
    assert!(
        modes.as_array().unwrap().iter().any(|m| m["id"] == "plan"),
        "{modes}"
    );
    assert_eq!(modes[0]["label"], agent["AvailableModes"][0]["label"]);
    assert_ne!(agent["Mode"], "plan");
    assert_eq!(
        cli(h, &["agent", "mode", short, " plan "], 0).await,
        json!({"agentId":short,"mode":"plan"})
    );
    assert_eq!(cli(h, &["inspect", id], 0).await["Mode"], "plan");
    let thinking = cli(h, &["agent", "update", short, "--thinking", " high "], 0).await;
    assert_eq!(thinking["thinkingOptionId"], "high");
    let updated = cli(
        h,
        &[
            "agent",
            "update",
            short,
            "--name",
            " Test ",
            "--label",
            "x=old,y=b=c",
            "--label",
            "x=new",
        ],
        0,
    )
    .await;
    assert_eq!(
        updated,
        json!({"agentId":id,"name":"Test","labels":"x=new,y=b=c","thinkingOptionId":"high","noticeType":null,"notice":null})
    );
    assert_eq!(cli(h, &["inspect", short], 0).await["Name"], "Test");
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test]
async fn validation_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    for (args, code) in [
        (
            vec!["update", "id", "--thinking", "high", "--name", "test"],
            "INVALID_OPTIONS",
        ),
        (vec!["update", "id"], "NO_CHANGES_PROVIDED"),
        (vec!["inspect"], "MISSING_AGENT_ID"),
        (vec!["mode", "id"], "MISSING_ARGUMENT"),
    ] {
        let mut command = vec!["agent"];
        command.extend(args);
        assert_eq!(cli(home.path(), &command, 1).await["error"]["code"], code);
    }
}
