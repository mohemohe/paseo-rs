use crate::{binary, fake_claude};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const DAEMON_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

fn require_fake_claude(test_name: &str) -> Option<PathBuf> {
    fake_claude::find()
        .map_err(|error| eprintln!("skipping {test_name}: {error}"))
        .ok()
}

fn cli_command(home: &Path) -> Command {
    let mut command = Command::new(binary::paseo_rs());
    command
        .arg("--home")
        .arg(home)
        .current_dir(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_AGENT_ID")
        .env_remove("PASEO_WORKSPACE_ID")
        .stdin(Stdio::null());
    command
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `command` to completion, bounded by `COMMAND_TIMEOUT`, and collects what it printed.
///
/// The output goes to unnamed temporary files, not pipes. On macOS the standard library creates
/// a pipe first and marks it close-on-exec afterwards, so a process another thread spawns in
/// between (the `agent run` a test keeps open, or the in-process daemon's Claude) inherits the
/// pipe's write end, and reading the pipe to EOF then waits for that process to exit. A file is
/// opened close-on-exec atomically and is read once this child has exited, whoever else holds it.
fn run_to_completion(mut command: Command, description: &str) -> Output {
    let stdout = tempfile::tempfile().expect("create the stdout capture file");
    let stderr = tempfile::tempfile().expect("create the stderr capture file");
    command
        .stdout(stdout.try_clone().expect("share the stdout capture file"))
        .stderr(stderr.try_clone().expect("share the stderr capture file"));
    let mut child = command.spawn().expect("spawn the test command");
    drop(command);
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return captured_output(status, stdout, stderr),
            Ok(None) => {}
            Err(error) => panic!("failed to wait for {description}: {error}"),
        }
        if started.elapsed() >= COMMAND_TIMEOUT {
            let _ = child.kill();
            let status = child.wait().expect("reap the timed-out command");
            let output = captured_output(status, stdout, stderr);
            panic!(
                "{description} timed out after {:?}\nstdout:\n{}\nstderr:\n{}",
                COMMAND_TIMEOUT,
                stdout_text(&output),
                stderr_text(&output)
            );
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn captured_output(status: ExitStatus, stdout: File, stderr: File) -> Output {
    Output {
        status,
        stdout: read_capture(stdout),
        stderr: read_capture(stderr),
    }
}

fn read_capture(mut file: File) -> Vec<u8> {
    file.seek(SeekFrom::Start(0))
        .expect("rewind the output capture file");
    let mut captured = Vec::new();
    file.read_to_end(&mut captured)
        .expect("read the output capture file");
    captured
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    timeout(
        DAEMON_TIMEOUT,
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_path_buf(),
            listen: "0".to_owned(),
        }),
    )
    .await
    .expect("daemon start should be bounded")
    .expect("daemon should start")
}

async fn shutdown_test_daemon(handle: DaemonHandle) {
    timeout(DAEMON_TIMEOUT, handle.shutdown())
        .await
        .expect("daemon shutdown should be bounded")
        .expect("daemon shutdown should succeed");
}

fn cli(home: &TempDir, args: &[&str]) -> Output {
    let mut command = cli_command(home.path());
    command.args(args);
    run_to_completion(command, &format!("paseo-rs {args:?}"))
}

fn success(home: &TempDir, args: &[&str]) -> String {
    let output = cli(home, args);
    assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    stdout_text(&output)
}

fn json_output(home: &TempDir, args: &[&str]) -> Value {
    serde_json::from_str(&success(home, args)).expect("JSON stdout")
}

#[test]
fn invalid_format_and_json_override() {
    let home = tempfile::tempdir().unwrap();
    let invalid = cli(&home, &["--format", "bogus", "daemon", "status"]);
    assert_eq!(invalid.status.code(), Some(1));
    let stderr = stderr_text(&invalid);
    assert!(
        stderr.starts_with("Error: Unsupported output format: bogus"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Supported formats: table, json, yaml"),
        "{stderr}"
    );

    let forced = cli(&home, &["--json", "--format", "bogus", "daemon", "status"]);
    assert_eq!(forced.status.code(), Some(0));
    assert!(!stderr_text(&forced).contains("INVALID_FORMAT"));
    let status: Value = serde_json::from_slice(&forced.stdout).unwrap();
    assert_eq!(status["localDaemon"], "stopped");

    let forced = cli(
        &home,
        &["--json", "--format", "bogus", "agent", "wait", "id"],
    );
    assert_eq!(forced.status.code(), Some(1));
    assert!(forced.stdout.is_empty());
    assert!(!stderr_text(&forced).contains("INVALID_FORMAT"));
    let error: Value = serde_json::from_slice(&forced.stderr).unwrap();
    assert_eq!(error["error"]["code"], "DAEMON_NOT_RUNNING");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("daemon is not running")
    );
}

#[test]
fn human_error_prefix_and_details() {
    let home = tempfile::tempdir().unwrap();
    for (force, no_color, prefix) in [
        ("1", true, "Error: "),
        ("0", false, "Error: "),
        ("false", false, "Error: "),
        ("1", false, "\x1b[31mError: \x1b[39m"),
    ] {
        let mut command = cli_command(home.path());
        command.env("FORCE_COLOR", force).env_remove("NO_COLOR");
        if no_color {
            command.arg("--no-color");
        }
        command.args(["workspace", "rename", "id"]);
        let output = run_to_completion(command, "workspace rename error");
        assert!(!output.status.success());
        assert_eq!(
            stderr_text(&output),
            format!(
                "{prefix}Title cannot be empty\nUsage: paseo workspace rename <workspace-id> <title> | --reset\n"
            )
        );
    }
}

#[test]
fn yaml_error_goes_to_stderr() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(
        &home,
        &[
            "agent",
            "wait",
            "unknown",
            "--timeout",
            "bad",
            "--format",
            "yaml",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = stderr_text(&output);
    assert!(stderr.starts_with("error:"), "{stderr}");
    let error: Value = yaml_serde::from_str(&stderr).unwrap();
    assert_eq!(error["error"]["code"], "INVALID_TIMEOUT");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_colors() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let run = |args: &[&str], force: bool| {
        let mut command = cli_command(home.path());
        command
            .args(args)
            .env_remove("FORCE_COLOR")
            .env_remove("NO_COLOR");
        if force {
            command.env("FORCE_COLOR", "1");
        }
        let output = run_to_completion(command, "provider colors");
        assert!(output.status.success(), "{output:?}");
        stdout_text(&output)
    };
    let plain = run(&["provider", "ls"], false);
    assert!(!plain.contains('\x1b'));
    let colored = run(&["provider", "ls"], true);
    assert!(colored.starts_with("\x1b[1mPROVIDER"), "{colored:?}");
    for args in [
        &["--no-color", "provider", "ls"][..],
        &["provider", "ls", "--no-color"],
        &["provider", "ls", "--json"],
        &["provider", "ls", "--format", "yaml"],
        &["provider", "ls", "--quiet"],
    ] {
        assert!(!run(args, true).contains('\x1b'), "{args:?}");
    }
    shutdown_test_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_status_formats() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let expected = json_output(&home, &["--json", "daemon", "status"]);
    assert_eq!(expected["running"], true);
    assert_eq!(
        json_output(&home, &["daemon", "status", "--format", "json"]),
        expected
    );
    assert_eq!(
        json_output(&home, &["--json", "--format", "bogus", "daemon", "status"]),
        expected
    );
    for args in [
        ["--format", "yaml", "daemon", "status"],
        ["daemon", "status", "-o", "yaml"],
        ["daemon", "status", "--format", " YAML "],
    ] {
        let stdout = success(&home, &args);
        // JSON is also valid YAML, so check the serialization as well.
        assert!(!stdout.trim_start().starts_with('{'), "{stdout}");
        assert_eq!(yaml_serde::from_str::<Value>(&stdout).unwrap(), expected);
    }
    shutdown_test_daemon(daemon).await;
}

fn agent_command(home: &TempDir, shortcut: bool, args: &[&str]) -> Value {
    let mut command = vec!["--json"];
    if !shortcut {
        command.push("agent");
    }
    command.extend_from_slice(args);
    json_output(home, &command)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shortcuts_and_list_formats() {
    let Some(fake) = require_fake_claude("shortcuts_and_list_formats") else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{"command":[fake]}}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start_test_daemon(&home).await;
    let cwd = home.path().canonicalize().unwrap();
    let path = cwd.to_str().unwrap();
    let workspace = json_output(
        &home,
        &[
            "workspace",
            "create",
            path,
            "--isolation",
            "local",
            "--json",
        ],
    );
    let workspace_id = workspace["workspaceId"].as_str().unwrap();
    let mut ids = Vec::new();
    let mut responses = Vec::new();
    for shortcut in [false, true] {
        let run = agent_command(&home, shortcut, &["run", "--cwd", path, "say hello"]);
        let id = run["agentId"].as_str().unwrap().to_owned();
        let send = agent_command(&home, shortcut, &["send", &id, "--no-wait", "again"]);
        let wait = agent_command(&home, shortcut, &["wait", &id]);
        let stop = agent_command(&home, shortcut, &["stop", &id]);
        assert_eq!(send["agentId"], id);
        assert_eq!(wait["agentId"], id);
        assert_eq!(wait["status"], "idle");
        assert_eq!(stop, json!({"stoppedCount":0,"agentIds":[]}));
        ids.push(id);
        responses.push([run, send, wait, stop]);
    }
    assert_ne!(ids[0], ids[1]);
    for (full, short) in responses[0].iter().zip(&responses[1]) {
        let mut normalized = short.clone();
        if normalized.get("agentId").is_some() {
            normalized["agentId"] = json!(ids[0]);
        }
        assert_eq!(&normalized, full);
    }

    let stdout = success(&home, &["agent", "ls", "--format", "yaml"]);
    assert!(stdout.starts_with("- "), "{stdout}");
    let agents: Value = yaml_serde::from_str(&stdout).unwrap();
    let rows = agents.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for id in ids {
        assert!(rows.iter().any(|row| row["id"] == id));
    }
    let expected: String = rows
        .iter()
        .map(|row| format!("{:.7}\n", row["id"].as_str().unwrap()))
        .collect();
    assert_eq!(success(&home, &["ls", "-q"]), expected);

    let workspaces = json_output(&home, &["workspace", "ls", "--json"]);
    assert_eq!(
        json_output(&home, &["workspace", "ls", "--format", "json"]),
        workspaces
    );
    let workspace_ids: Vec<_> = workspaces
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["workspaceId"].as_str().unwrap())
        .collect();
    assert!(workspace_ids.contains(&workspace_id));
    let table = success(&home, &["workspace", "ls"]);
    let body = success(&home, &["workspace", "ls", "--no-headers"]);
    assert!(table.starts_with("WORKSPACE ID"), "{table}");
    for (text, skip) in [(&table, 1), (&body, 0)] {
        let ids: Vec<_> = text
            .lines()
            .skip(skip)
            .map(|line| line.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(ids, workspace_ids);
    }
    assert_eq!(
        success(&home, &["workspace", "ls", "-q"]),
        workspace_ids.join("\n") + "\n"
    );
    shutdown_test_daemon(daemon).await;
}
