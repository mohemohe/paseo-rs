//! `terminal`, `script`, `worktree`, `heartbeat` and `host` against an in-process daemon.

use crate::{binary, daemon};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn command(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(binary::paseo_rs())
        .current_dir(home.join("repo"))
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_WORKSPACE_ID")
        .env("PASEO_AGENT_ID", "0f8fad5b-d9cb-469f-a165-70867728950e")
        .env("PASEO_HOME", home)
        .args(args)
        .output()
        .expect("run paseo-rs")
}

fn cli(home: &Path, args: &[&str]) -> Value {
    let out = command(home, &[&["--json"], args].concat());
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn error(home: &Path, args: &[&str]) -> Value {
    let out = command(home, &[&["--json"], args].concat());
    assert!(!out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].take()
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn repository(home: &Path) {
    let repo = home.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let config = json!({"scripts": {"wait": {"command": "sleep 60"}}});
    std::fs::write(repo.join("paseo.json"), config.to_string()).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminals_and_scripts() {
    let home = tempfile::tempdir().unwrap();
    let handle = daemon::start_test_daemon(&home).await;
    let h = &home.path().canonicalize().unwrap();
    repository(h);

    let missing = error(h, &["script", "ls"]);
    assert_eq!(missing["code"], "WORKSPACE_NOT_FOUND");
    let created = cli(h, &["terminal", "create", "--name", "Shell"]);
    let id = created["id"].as_str().unwrap();
    let workspace = created["workspaceId"].as_str().unwrap();
    assert_eq!(created["cwd"], h.join("repo").to_str().unwrap());
    assert_eq!(cli(h, &["terminal", "ls"]), json!([created]));
    let listed = cli(h, &["terminal", "ls", "--workspace", workspace]);
    assert_eq!(listed, json!([created]));
    let second = cli(h, &["terminal", "create", "--workspace", workspace]);
    assert_eq!(second["cwd"], created["cwd"]);
    let all = cli(h, &["terminal", "ls", "--all"]);
    assert_eq!(all.as_array().unwrap().len(), 2);

    let sent = cli(h, &["terminal", "send-keys", "shell", "echo a42b", "Enter"]);
    assert_eq!(sent, json!({"terminalId": id, "keysSent": 10}));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = command(h, &["terminal", "capture", &id[..8], "--scrollback"]);
        if String::from_utf8_lossy(&out.stdout).contains("a42b") {
            break;
        }
        assert!(Instant::now() < deadline, "{out:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let captured = cli(h, &["terminal", "capture", id, "--start", "-1"]);
    assert_eq!(captured["terminalId"], id);
    assert!(captured["lines"].is_array() && captured["totalLines"].is_u64());
    let killed = cli(h, &["terminal", "kill", "Shell"]);
    assert_eq!(killed, json!({"terminalId": id, "success": true}));
    assert_eq!(
        error(h, &["terminal", "kill", id])["code"],
        "TERMINAL_NOT_FOUND"
    );

    let scripts = cli(h, &["script", "ls"]);
    assert_eq!(scripts[0]["scriptName"], "wait");
    assert_eq!(scripts[0]["lifecycle"], "stopped");
    let started = cli(h, &["script", "start", "wait"]);
    assert_eq!(started["lifecycle"], "running");
    let stopped = cli(h, &["script", "stop", "wait", "--workspace", workspace]);
    assert_eq!(stopped["scriptName"], "wait");
    let unknown = error(h, &["script", "start", "none"]);
    assert_eq!(
        unknown,
        json!({
            "code": "WORKSPACE_SCRIPT_START_FAILED",
            "message": "Script 'none' is not configured in paseo.json",
        })
    );
    daemon::shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktrees_by_their_older_name() {
    let home = tempfile::tempdir().unwrap();
    let handle = daemon::start_test_daemon(&home).await;
    let h = &home.path().canonicalize().unwrap();
    repository(h);
    let created = cli(
        h,
        &[
            "worktree",
            "create",
            "--mode",
            "branch-off",
            "--new-branch",
            "topic",
        ],
    );
    assert_eq!(created["name"], "topic");
    let path = Path::new(created["worktreePath"].as_str().unwrap());
    let listed = cli(h, &["worktree", "ls"]);
    assert_eq!(listed[0]["name"], "topic");
    assert_eq!(listed[0]["branch"], "topic");
    assert_eq!(listed[0]["agent"], "-");

    std::fs::write(path.join("new.txt"), "x").unwrap();
    let blocked = error(h, &["worktree", "archive", "topic"]);
    assert_eq!(blocked["code"], "WORKTREE_ARCHIVE_BLOCKED");
    assert!(blocked["details"]["warnings"][0]["message"].is_string());
    assert!(path.exists());
    let archived = cli(h, &["worktree", "archive", "topic", "--force"]);
    assert_eq!(archived["name"], "topic");
    assert_eq!(archived["status"], "archived");
    assert!(!path.exists());
    assert_eq!(
        error(h, &["worktree", "archive", "topic"])["code"],
        "WORKTREE_NOT_FOUND"
    );
    daemon::shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosts_and_heartbeats() {
    let home = tempfile::tempdir().unwrap();
    let handle = daemon::start_test_daemon(&home).await;
    let h = &home.path().canonicalize().unwrap();
    repository(h);
    assert_eq!(cli(h, &["host", "ls"]), json!([]));
    let unknown = error(h, &["host", "inspect", "x"]);
    assert_eq!(unknown["code"], "host_unknown");
    let far_home = tempfile::tempdir().unwrap();
    let far = daemon::start_test_daemon(&far_home).await;
    let address = far.local_addr().to_string();
    let args = ["host", "add", &address, "--label", "Far", "--meta", "a=1"];
    let added = cli(h, &[&args[..], &["--meta", "b=2=3"]].concat());
    assert_eq!(added["label"], "Far");
    assert_eq!(added["metadata"], json!({"a": "1", "b": "2=3"}));
    let host = added["registrationId"].as_str().unwrap();
    let args = ["host", "update", host, "--label", "", "--meta", "c=4"];
    let updated = cli(h, &[&args[..], &["--remove-meta", "a"]].concat());
    assert_eq!(updated["label"], Value::Null);
    assert_eq!(updated["metadata"], json!({"b": "2=3", "c": "4"}));
    assert_eq!(cli(h, &["host", "disable", host])["enabled"], false);
    assert_eq!(cli(h, &["host", "enable", host])["enabled"], true);
    assert_eq!(cli(h, &["host", "inspect", host])["registrationId"], host);
    assert_eq!(cli(h, &["host", "rm", host])["registrationId"], host);
    assert_eq!(cli(h, &["host", "ls"]), json!([]));
    daemon::shutdown_test_daemon(far).await;

    let args = ["heartbeat", "create", " check ", "--cron", "0 * * * *"];
    let created = cli(h, &[&args[..], &["--max-runs", "3"]].concat());
    assert_eq!(created["target"], "agent:0f8fad5");
    assert_eq!(created["cadence"], "cron:0 * * * *");
    let id = created["id"].as_str().unwrap();
    let args = ["heartbeat", "update", id, "--cron", "5 * * * *"];
    let updated = cli(h, &[&args[..], &["--timezone", "Asia/Tokyo"]].concat());
    assert_eq!(updated["cadence"], "cron:5 * * * * (Asia/Tokyo)");
    let deleted = cli(h, &["heartbeat", "delete", id]);
    assert_eq!(deleted, json!({"id": id, "status": "deleted"}));

    // Another agent's schedule is not a heartbeat of this one.
    let args = ["schedule", "create", "p", "--every", "1h", "--provider"];
    let other = cli(h, &[&args[..], &["claude"]].concat());
    let other = other["id"].as_str().unwrap();
    let refused = error(h, &["heartbeat", "delete", other]);
    assert_eq!(refused["code"], "HEARTBEAT_DELETE_FAILED");
    daemon::shutdown_test_daemon(handle).await;
}
