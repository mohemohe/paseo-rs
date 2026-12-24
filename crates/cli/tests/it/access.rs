use std::process::Output;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;

use crate::binary;
use crate::daemon::{shutdown_test_daemon, start_test_daemon};

async fn access(home: &TempDir, args: &[&str]) -> Output {
    let run = Command::new(binary::paseo_rs())
        .env("HOME", home.path())
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_PASSWORD")
        .args(["--json", "--home"])
        .arg(home.path())
        .arg("access")
        .args(args)
        .kill_on_drop(true)
        .output();
    timeout(Duration::from_secs(60), run)
        .await
        .expect("CLI timed out")
        .unwrap()
}

async fn success(home: &TempDir, args: &[&str]) -> Value {
    let output = access(home, args).await;
    assert!(output.status.success(), "{args:?}: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn failure(home: &TempDir, args: &[&str]) -> Value {
    let output = access(home, args).await;
    assert!(!output.status.success(), "{args:?}: {output:?}");
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    error["error"]["code"].clone()
}

/// Turns access control on, then invites someone and takes the invitation back.
async fn manage(home: &TempDir, offline: bool) {
    let status = success(home, &["status"]).await;
    assert_eq!(status["mode"], "open", "{status}");
    assert_eq!(status["account"]["id"], "owner", "{status}");
    assert_eq!(status["offline"], offline, "{status}");
    let status = success(home, &["enable"]).await;
    assert_eq!(status["mode"], "protected", "{status}");

    let invited = success(home, &["invite", "--account", "Teammate"]).await;
    let id = invited["invitationId"].as_str().unwrap();
    assert!(invited["token"].is_string(), "{invited}");
    assert_eq!(invited["target"]["role"], "collaborator", "{invited}");
    let listed = success(home, &["ls"]).await;
    assert_eq!(listed["accounts"][0]["id"], "owner", "{listed}");
    assert_eq!(listed["invitations"][0]["target"], "Teammate", "{listed}");
    let revoked = success(home, &["revoke", id]).await;
    assert_eq!(revoked["kind"], "invitation", "{revoked}");
    let listed = success(home, &["ls"]).await;
    assert_eq!(listed["invitations"].as_array().unwrap().len(), 0);

    assert_eq!(failure(home, &["revoke", id]).await, "NOT_FOUND");
    assert_eq!(failure(home, &["revoke", "someone"]).await, "INVALID_ID");
    assert_eq!(failure(home, &["invite"]).await, "INVALID_OPTIONS");
}

#[tokio::test]
async fn manages_a_stopped_daemon_and_the_next_start_keeps_it() {
    let home = tempfile::tempdir().unwrap();
    manage(&home, true).await;
    let daemon = start_test_daemon(&home).await;
    let status = success(&home, &["status"]).await;
    assert_eq!(status["mode"], "protected", "{status}");
    assert_eq!(status["offline"], false, "{status}");
    shutdown_test_daemon(daemon).await;
}

#[tokio::test]
async fn manages_a_running_daemon() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    manage(&home, false).await;
    let status = success(&home, &["disable"]).await;
    assert_eq!(status["mode"], "open", "{status}");
    assert_eq!(status["relayRequiresAuth"], true, "{status}");
    shutdown_test_daemon(daemon).await;
}
