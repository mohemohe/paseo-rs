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
    let fake = fake_claude::find().expect("fake Claude is required for provider tests");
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

async fn cli(home: &Path, args: &[&str], exit: i32) -> String {
    let output = timeout(
        Duration::from_secs(20),
        Command::new(binary::paseo_rs())
            .arg("--home")
            .arg(home)
            .arg("provider")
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
    String::from_utf8_lossy(if exit == 0 {
        &output.stdout
    } else {
        &output.stderr
    })
    .into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_ls() {
    let (home, daemon) = setup("stream").await;
    let rows: Value = serde_json::from_str(&cli(home.path(), &["ls", "--json"], 0).await).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == "claude")
        .unwrap();
    assert_eq!(row.as_object().unwrap().len(), 6);
    assert_eq!(row["label"], "Claude");
    assert_eq!(row["status"], "available");
    assert_eq!(row["enabled"], "Enabled");
    assert!(matches!(
        row["defaultMode"].as_str(),
        Some("auto" | "default")
    ));
    assert!(row["modes"].as_str().unwrap().contains(", "));
    assert!(
        cli(home.path(), &["ls", "-q"], 0)
            .await
            .lines()
            .any(|line| line == "claude")
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_models() {
    let (home, daemon) = setup("stream").await;
    let h = home.path();
    let rows: Value =
        serde_json::from_str(&cli(h, &["models", "claude", "--json"], 0).await).unwrap();
    let rows = rows.as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        assert_eq!(
            row.as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "model",
                "id",
                "description",
                "thinkingOptionIds",
                "defaultThinkingOptionId",
                "thinkingOptions"
            ])
        );
        assert!(row["description"].is_string());
        let ids = row["thinkingOptionIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            row["thinkingOptions"],
            if ids.is_empty() {
                "none".to_owned()
            } else {
                ids.join(", ")
            }
        );
    }
    let table = cli(h, &["models", "Claude", "--thinking"], 0).await;
    assert_eq!(
        table
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["ID", "MODEL", "THINKING", "IDS", "DEFAULT", "THINKING"]
    );
    let quiet = cli(h, &["models", "claude", "-q"], 0).await;
    assert!(
        quiet
            .lines()
            .eq(rows.iter().map(|r| r["id"].as_str().unwrap()))
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_provider() {
    let (home, daemon) = setup("stream").await;
    let error: Value =
        serde_json::from_str(&cli(home.path(), &["models", "Missing", "--json"], 1).await).unwrap();
    assert_eq!(error["error"]["code"], "PROVIDER_ERROR");
    assert_eq!(
        error["error"]["message"],
        "Failed to fetch models for Missing: Unknown provider: missing"
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_diagnostic() {
    let (home, daemon) = setup("stream").await;
    let h = home.path();
    let report: Value =
        serde_json::from_str(&cli(h, &["diagnostic", " Claude ", "--json"], 0).await).unwrap();
    assert_eq!(report.as_object().unwrap().len(), 2);
    assert_eq!(report["provider"], "claude");
    assert!(
        report["diagnostic"]
            .as_str()
            .unwrap()
            .starts_with("Claude Code\n")
    );
    assert_eq!(
        cli(h, &["diagnostic", " Missing "], 0).await,
        "missing\n  Error: Provider missing is not configured\n"
    );
    assert_eq!(
        cli(h, &["diagnostic", " Claude ", "-q"], 0).await,
        "claude\n"
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
