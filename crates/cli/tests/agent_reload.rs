#[path = "support/binary.rs"]
mod binary;

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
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

#[path = "../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

fn cli_command(home: &Path) -> Command {
    let mut command = Command::new(binary::paseo_rs());
    command
        .arg("--home")
        .arg(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_AGENT_ID")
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

fn run_cli(home: &Path, args: &[&str]) -> Output {
    let mut command = cli_command(home);
    command.args(args);
    run_to_completion(command, &format!("paseo-rs {args:?}"))
}

fn assert_success(output: &Output, args: &[&str]) {
    assert!(
        output.status.success(),
        "paseo-rs {args:?} should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout_text(output),
        stderr_text(output)
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_by_prefix_and_report_missing_agent() {
    let Ok(fake) = fake_claude::find() else {
        eprintln!("skipping agent reload: paseo-agent-fake-claude is not built");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let workdir = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake], "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream"}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = start_test_daemon(&home).await;
    let run = |args: &[&str]| {
        let output = run_cli(home.path(), args);
        assert_success(&output, args);
        stdout_text(&output)
    };
    let created: Value = serde_json::from_str(&run(&[
        "--json",
        "agent",
        "run",
        "--cwd",
        workdir.path().to_str().unwrap(),
        "say hello",
    ]))
    .unwrap();
    let id = created["agentId"].as_str().unwrap();
    let prefix = &id[..8];
    let table = run(&["agent", "reload", prefix]);
    let cells: Vec<_> = table.split_whitespace().collect();
    assert_eq!(
        &cells[..6],
        ["AGENT", "ID", "STATUS", "TIMELINE", &id[..7], "reloaded"]
    );
    assert_eq!(cells.len(), 7);
    assert!(cells[6].parse::<u64>().unwrap() > 0);
    let result: Value = serde_json::from_str(&run(&["--json", "agent", "reload", prefix])).unwrap();
    let size = result["timelineSize"].as_u64().unwrap();
    assert!(size > 0);
    assert_eq!(
        result,
        json!({"agentId":id,"status":"reloaded","timelineSize":size})
    );

    let missing = run_cli(home.path(), &["--json", "agent", "reload", "nonexistent"]);
    assert!(!missing.status.success());
    let error: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(error["error"]["code"], "AGENT_NOT_FOUND");
    assert_eq!(error["error"]["message"], "Agent not found: nonexistent");
    shutdown_test_daemon(daemon).await;
}
