use crate::{binary, fake_claude};
use std::{fs, path::Path, process::Stdio, sync::Arc, time::Duration};

use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon_with_integrations,
};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

const TIMEOUT: Duration = Duration::from_secs(10);

enum Login {
    Active,
    Expired,
    Missing,
}

async fn setup(login: Login) -> (TempDir, DaemonHandle) {
    let fake = fake_claude::find().expect("fake Claude is required for usage tests");
    let home = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake], "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream"}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_owned(),
                listen: "0".into(),
            },
            DaemonIntegrations {
                network_interfaces: std::sync::Arc::new(
                    paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
                ),
                tunnels: Vec::new(),
                claude_usage: Arc::new(FakeClaude { login }),
                commit_message_generator: Arc::new(
                    paseo_daemon::integrations::OfflineCommitMessageGenerator,
                ),
                gh_program: home.path().join("missing-gh"),
                ssh_program: home.path().join("missing-ssh"),
                glab_program: home.path().join("missing-glab"),
                ..Default::default()
            },
        ),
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
            .arg("usage")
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

struct FakeClaude {
    login: Login,
}
impl ClaudeUsageBackend for FakeClaude {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        if matches!(self.login, Login::Missing) {
            return None;
        }
        Some(ClaudeCredentials {
            access_token: "test-token".into(),
            expires_at_ms: matches!(self.login, Login::Expired).then_some(1000),
            subscription_type: Some("max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            account_uuid: Some("acct".into()),
            organization_uuid: Some("org".into()),
            route: r#"{"store":"claude","path":"/fake/.credentials.json"}"#.into(),
        })
    }
    fn fetch(&self, path: &str, token: &str) -> Result<ClaudeHttpResponse, String> {
        assert_eq!(token, "test-token");
        let (status, body) = if path == "usage" {
            (200, json!({"five_hour":{"utilization":42}}))
        } else {
            (404, json!({}))
        };
        Ok(ClaudeHttpResponse {
            status,
            body: body.to_string(),
            retry_after: None,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_and_inspect() {
    let (home, daemon) = setup(Login::Active).await;
    let h = home.path();
    let rows: Value =
        serde_json::from_str(&cli(h, &["ls", "--json", "--refresh"], 0).await).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let entry = &rows[0];
    assert_eq!(entry["sourceId"], "claude");
    assert_eq!(entry["report"]["windows"][0]["usedPct"], 42.0);
    assert!(entry["icon"].is_string());
    let id = entry["id"].as_str().unwrap();
    assert_eq!(cli(h, &["ls", "-q"], 0).await.trim(), id);
    let table = cli(h, &["ls"], 0).await;
    for text in [
        "REPORT ID",
        "SOURCE",
        "ACCOUNT",
        "STATUS",
        "USAGE",
        "FETCHED (LATEST ATTEMPT)",
        id,
        "42% used, 58% remaining",
        "Last successful:",
    ] {
        assert!(table.contains(text), "{table}");
    }
    assert_eq!(cli(h, &[], 0).await, table);
    let inspected: Value =
        serde_json::from_str(&cli(h, &["inspect", id, "--json"], 0).await).unwrap();
    assert_eq!(&inspected, entry);
    let details = cli(h, &["inspect", id, "--refresh"], 0).await;
    for text in [
        "Source ID: claude",
        "Latest attempt:",
        "Last successful:",
        "Plan: Max 20x",
        "[five_hour]",
        "Resets:",
        "Balances:",
        "Details:",
    ] {
        assert!(details.contains(text), "{details}");
    }
    let error: Value =
        serde_json::from_str(&cli(h, &["inspect", "claude", "--json"], 1).await).unwrap();
    assert_eq!(
        error["error"],
        json!({"code":"REPORT_NOT_FOUND","message":"Unknown usage report: claude"})
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_login() {
    let (home, daemon) = setup(Login::Missing).await;
    assert_eq!(
        cli(home.path(), &["ls"], 0).await.trim(),
        "No usage reports returned"
    );
    assert_eq!(cli(home.path(), &["--json"], 0).await.trim(), "[]");
    assert!(cli(home.path(), &["-q"], 0).await.is_empty());
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[tokio::test]
async fn inspect_rejects_agent_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let error: Value = serde_json::from_str(
        &cli(
            home.path(),
            &["inspect", "report", "--agent", "a", "--json"],
            1,
        )
        .await,
    )
    .unwrap();
    assert_eq!(error["error"]["code"], "INVALID_OPTIONS");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("--agent cannot be combined with usage inspect.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_login_shows_remedy() {
    let (home, daemon) = setup(Login::Expired).await;
    let h = home.path();
    let id = cli(h, &["ls", "-q"], 0).await;
    let table = cli(h, &["ls", "--no-headers"], 0).await;
    assert!(!table.contains("REPORT ID"));
    let details = cli(h, &["inspect", id.trim()], 0).await;
    for output in [&table, &details] {
        assert!(
            output.contains(
                "Login expired at 1970-01-01T00:00:01.000Z. Run claude to refresh login."
            )
        );
        assert!(output.contains("No successful update"));
    }
    assert!(details.contains("Login failures:\n  Claude: Login expired"));
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
