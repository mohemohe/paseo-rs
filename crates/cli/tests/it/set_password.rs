use std::fs;
use std::process::{Output, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_core::auth::{bcrypt_hash, bcrypt_verify};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::binary;
use crate::daemon::{shutdown_test_daemon, start_test_daemon};

fn cli(home: &TempDir, host: Option<&str>) -> Command {
    let mut cmd = Command::new(binary::paseo_rs());
    cmd.env("HOME", home.path())
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_PASSWORD")
        .arg("--json");
    match host {
        Some(host) => cmd.args(["--host", host]),
        None => cmd.arg("--home").arg(home.path()),
    };
    cmd.arg("daemon");
    cmd
}

async fn run(cmd: &mut Command, input: &str) -> Output {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .await
        .unwrap();
    // Cost-12 bcrypt can take several seconds in debug builds.
    timeout(Duration::from_secs(90), child.wait_with_output())
        .await
        .expect("CLI timed out")
        .unwrap()
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_error(output: Output, code: &str) {
    assert!(!output.status.success(), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], code, "{error}");
}

fn config(home: &TempDir) -> Value {
    serde_json::from_slice(&fs::read(home.path().join("config.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn stopped_writes_and_removes_hash_preserving_other_settings() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"}}"#,
    )
    .unwrap();
    let result = success(
        run(
            cli(&home, None).arg("set-password"),
            "test pass\r\nignored\n",
        )
        .await,
    );
    assert_eq!(result["appliedLive"], false);
    let saved = config(&home);
    let hash = saved["daemon"]["auth"]["password"].as_str().unwrap();
    assert_eq!(hash.split('$').nth(2), Some("12"));
    assert!(bcrypt_verify("test pass", hash));
    success(run(cli(&home, None).args(["set-password", "--remove"]), "").await);
    let saved = config(&home);
    assert!(saved["daemon"]["auth"].get("password").is_none());
    assert_eq!(saved["daemon"]["listen"], "0");
}

#[tokio::test]
async fn rejects_invalid_input_and_explicit_host_before_writing() {
    let home = tempfile::tempdir().unwrap();
    assert_error(
        run(cli(&home, None).arg("set-password"), "\n").await,
        "PASSWORD_REQUIRED",
    );
    assert_error(
        run(cli(&home, None).arg("set-password"), &"é".repeat(37)).await,
        "INVALID_PASSWORD",
    );
    assert_error(
        run(
            cli(&home, Some("127.0.0.1:0")).args(["set-password", "--remove"]),
            "",
        )
        .await,
        "LOCAL_OPERATION",
    );
    assert!(!home.path().join("config.json").exists());
}

async fn assert_reachable(home: &TempDir, host: Option<&str>) {
    let status = success(run(cli(home, host).arg("status"), "").await);
    assert_eq!(status["connected"], true, "{status}");
    assert!(status["workerPid"].is_number(), "{status}");
}

#[tokio::test]
async fn live_change_requires_password_but_accepts_home_credential() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let result = success(run(cli(&home, None).arg("set-password"), "new-password\n").await);
    assert_eq!(result["appliedLive"], true);
    assert_eq!(result["passwordConfigured"], true);
    assert_eq!(result["disconnectedSessionCount"], 0);
    assert_reachable(&home, None).await;

    let (mut ws, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    ws.send(Message::text(
        json!({
            "type":"hello", "clientId":"anonymous-cli", "clientType":"cli",
            "protocolVersion":1, "capabilities":{"hello_rejection":true}
        })
        .to_string(),
    ))
    .await
    .unwrap();
    let reply = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let rejection: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(rejection["type"], "hello.rejected");
    assert_eq!(rejection["reason"], "password_required");

    // Password management must prefer the local credential even with a stale environment.
    let removed = success(
        run(
            cli(&home, None)
                .env("PASEO_PASSWORD", "stale")
                .args(["set-password", "--remove"]),
            "",
        )
        .await,
    );
    assert_eq!(removed["appliedLive"], true);
    assert_eq!(removed["passwordConfigured"], false);
    shutdown_test_daemon(daemon).await;
}

#[tokio::test]
async fn tcp_host_uses_query_password_from_another_home() {
    let home = tempfile::tempdir().unwrap();
    let client = tempfile::tempdir().unwrap();
    let hash = bcrypt_hash("correct", 4).unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":hash}}}).to_string(),
    )
    .unwrap();
    let daemon = start_test_daemon(&home).await;
    let host = format!("tcp://{}?password=", daemon.local_addr());
    assert_reachable(&client, Some(&format!("{host}correct"))).await;
    assert_error(
        run(
            cli(&client, Some(&format!("{host}wrong"))).arg("status"),
            "",
        )
        .await,
        "INCORRECT_PASSWORD",
    );
    shutdown_test_daemon(daemon).await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_host_reaches_daemon() {
    use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let host = format!("unix://{}", home.path().join("p.sock").display());
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().to_path_buf(),
            listen: host.clone(),
        },
        crate::offline_daemon::integrations_for(home.path()),
    )
    .await
    .unwrap();
    assert_reachable(&home, Some(&host)).await;
    shutdown_test_daemon(daemon).await;
}
