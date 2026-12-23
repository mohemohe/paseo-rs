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

fn write_fake_claude_config(home: &TempDir, fake_claude: &Path, script: Option<&str>) {
    write_fake_claude_config_with_env(home, fake_claude, script, &[]);
}

fn write_fake_claude_config_with_env(
    home: &TempDir,
    fake_claude: &Path,
    script: Option<&str>,
    extra_env: &[(&str, &str)],
) {
    let mut env = serde_json::Map::new();
    if let Some(script) = script {
        env.insert(
            "PASEO_FAKE_CLAUDE_SCRIPT".to_owned(),
            Value::String(script.to_owned()),
        );
    }
    for &(key, value) in extra_env {
        env.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    let mut provider = json!({
        "command": [fake_claude.to_string_lossy()],
    });
    if !env.is_empty() {
        provider["env"] = Value::Object(env);
    }
    let config = json!({
        "agents": {
            "providers": {
                "claude": provider,
            }
        }
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write test daemon config");
}

fn cli_command(home: &Path) -> Command {
    let mut command = Command::new(binary::paseo_rs());
    command
        .arg("--home")
        .arg(home)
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

fn run_cli(home: &Path, args: &[&str]) -> Output {
    run_cli_in(home, args, None)
}

fn run_cli_in(home: &Path, args: &[&str], cwd: Option<&Path>) -> Output {
    let mut command = cli_command(home);
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    run_to_completion(command, &format!("paseo-rs {args:?}"))
}

fn run_cli_with_env(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = cli_command(home);
    command.args(args);
    for &(key, value) in env {
        command.env(key, value);
    }
    run_to_completion(command, &format!("paseo-rs {args:?}"))
}

/// The collected output of a command ends when the command exits, even while another process
/// still holds the command's stdout, as a concurrently spawned child that inherited it does.
#[cfg(unix)]
#[test]
fn command_output_is_collected_when_the_command_exits() {
    let scratch = tempfile::tempdir().expect("create a scratch directory");
    let pid_file = scratch.path().join("holder.pid");
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("sleep 30 & echo $! > \"$1\"; echo exited")
        .arg("sh")
        .arg(&pid_file)
        .stdin(Stdio::null());
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(run_to_completion(command, "sh holding its stdout open"));
    });
    let collected = receiver.recv_timeout(Duration::from_secs(10));
    if let Ok(holder) = fs::read_to_string(&pid_file) {
        let _ = Command::new("kill").arg(holder.trim()).status();
    }
    let output = collected
        .expect("the output should be collected when sh exits, not when its background child does");
    assert!(output.status.success(), "sh should succeed: {output:?}");
    assert_eq!(stdout_text(&output), "exited\n");
}

async fn run_cli_async(home: &Path, args: &[&str], cwd: Option<PathBuf>) -> Output {
    let home = home.to_path_buf();
    let args = args
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let arguments = args.iter().map(String::as_str).collect::<Vec<_>>();
        run_cli_in(&home, &arguments, cwd.as_deref())
    })
    .await
    .expect("CLI subprocess task should finish")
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

fn parse_json_stdout(output: &Output, description: &str) -> Value {
    serde_json::from_str(&stdout_text(output)).unwrap_or_else(|error| {
        panic!(
            "{description} should emit valid JSON: {error}\nstdout:\n{}\nstderr:\n{}",
            stdout_text(output),
            stderr_text(output)
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_create_and_ls() {
    let home = tempfile::tempdir().expect("create temporary paseo home");
    let handle = start_test_daemon(&home).await;

    let workspace_dir = home.path().join("project-dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace target directory");
    let workspace_arg = workspace_dir.to_string_lossy().into_owned();

    let args = [
        "workspace",
        "create",
        workspace_arg.as_str(),
        "--isolation",
        "local",
    ];
    let create_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&create_output, &args);
    let stdout = stdout_text(&create_output);
    assert!(
        stdout.contains("WORKSPACE ID"),
        "create should print the workspace table header: {stdout}"
    );
    assert!(
        stdout.contains("wks_"),
        "create output should contain the workspace id: {stdout}"
    );

    let args = [
        "--json",
        "workspace",
        "create",
        workspace_arg.as_str(),
        "--isolation",
        "local",
    ];
    let json_create_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&json_create_output, &args);
    let created = parse_json_stdout(&json_create_output, "workspace create --json");
    assert!(
        created["workspaceId"]
            .as_str()
            .is_some_and(|id| id.starts_with("wks_")),
        "create JSON should include a workspace id: {created}"
    );
    assert_eq!(
        created["isolation"],
        json!("local"),
        "create JSON should report local isolation: {created}"
    );

    let args = ["--json", "workspace", "ls"];
    let list_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&list_output, &args);
    let listed = parse_json_stdout(&list_output, "workspace ls --json");
    let entries = listed
        .as_array()
        .expect("workspace ls --json should be an array");
    assert!(
        entries
            .iter()
            .any(|entry| entry["workspaceId"] == created["workspaceId"]),
        "workspace ls should contain the created workspace: {listed}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_resolves_exact_workspace_from_env() {
    let Some(fake) = require_fake_claude("agent_run_resolves_exact_workspace_from_env") else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    write_fake_claude_config(&home, &fake, Some("stream"));
    let handle = start_test_daemon(&home).await;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let args = [
        "--json",
        "workspace",
        "create",
        cwd.to_str().unwrap(),
        "--isolation",
        "local",
    ];
    let output = run_cli(home.path(), &args);
    assert_success(&output, &args);
    let created = parse_json_stdout(&output, "workspace create");
    let id = created["workspaceId"].as_str().unwrap();
    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        home.path().to_str().unwrap(),
        "hello",
    ];
    let output = run_cli_with_env(
        home.path(),
        &args,
        &[("PASEO_WORKSPACE_ID", &format!(" {id} "))],
    );
    assert_success(&output, &args);
    assert_eq!(parse_json_stdout(&output, "agent run")["cwd"], json!(cwd));
    let missing = run_cli_with_env(home.path(), &args, &[("PASEO_WORKSPACE_ID", "wks_unknown")]);
    assert!(!missing.status.success());
    assert!(
        stderr_text(&missing).contains("WORKSPACE_NOT_FOUND"),
        "{missing:?}"
    );
    let agents = parse_json_stdout(
        &run_cli(home.path(), &["--json", "agent", "ls", "--global"]),
        "agent ls",
    );
    assert_eq!(agents.as_array().unwrap().len(), 1);
    assert_eq!(agents[0]["workspaceId"], id);
    assert_eq!(agents[0]["cwd"], json!(cwd));
    let workspaces = parse_json_stdout(
        &run_cli(home.path(), &["--json", "workspace", "ls"]),
        "workspace ls",
    );
    assert_eq!(workspaces.as_array().unwrap().len(), 1);
    assert_eq!(workspaces[0]["workspaceId"], id);
    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_ls_send_wait_flow() {
    let Some(fake_claude) = require_fake_claude("agent_run_ls_send_wait_flow") else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("stream"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    // Canonicalize so the CLI process cwd (which the kernel reports with
    // symlinks resolved) matches the path stored for the agent.
    let workdir = workdir.canonicalize().expect("canonicalize agent workdir");
    let workdir_arg = workdir.to_string_lossy().into_owned();

    let args = ["agent", "run", "--cwd", workdir_arg.as_str(), "say hello"];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);
    let stdout = stdout_text(&run_output);
    assert!(stdout.starts_with("AGENT ID"), "{stdout}");
    assert!(!stdout.contains("Hello world"), "{stdout}");

    let args = ["--json", "agent", "ls"];
    let list_output = run_cli_async(home.path(), &args, Some(workdir.clone())).await;
    assert_success(&list_output, &args);
    let listed = parse_json_stdout(&list_output, "agent ls --json");
    let entries = listed
        .as_array()
        .expect("agent ls --json should be an array");
    assert_eq!(
        entries.len(),
        1,
        "agent ls should list exactly the created agent: {listed}"
    );
    let agent_id = entries[0]["id"]
        .as_str()
        .expect("agent list entries should include the full id")
        .to_owned();
    assert_eq!(
        stdout.lines().nth(1).unwrap().split_whitespace().next(),
        Some(agent_id.as_str())
    );
    assert_eq!(
        entries[0]["status"],
        json!("idle"),
        "completed agent should be idle: {listed}"
    );

    let args = [
        "--json",
        "agent",
        "send",
        agent_id.as_str(),
        "say hello again",
    ];
    let send_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&send_output, &args);
    let sent = parse_json_stdout(&send_output, "agent send --json");
    assert_eq!(
        sent["status"],
        json!("completed"),
        "agent send should complete against the fake stream turn: {sent}"
    );
    assert_eq!(sent["agentId"], json!(agent_id));

    let args = [
        "--json",
        "agent",
        "wait",
        agent_id.as_str(),
        "--timeout",
        "5",
    ];
    let wait_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&wait_output, &args);
    let waited = parse_json_stdout(&wait_output, "agent wait --json");
    assert!(
        waited["message"]
            .as_str()
            .unwrap()
            .starts_with("Agent is idle.\nLast 5 activity items:\n"),
        "{waited}"
    );
    assert_eq!(
        waited["status"],
        json!("idle"),
        "agent wait should report the idle agent: {waited}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_permission_succeeds_and_stays_pending() {
    let Some(fake_claude) = require_fake_claude("agent_run_permission_succeeds_and_stays_pending")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("permission-allow"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    // Canonicalize so the CLI process cwd (which the kernel reports with
    // symlinks resolved) matches the path stored for the agent.
    let workdir = workdir.canonicalize().expect("canonicalize agent workdir");
    let workdir_arg = workdir.to_string_lossy().into_owned();

    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        workdir_arg.as_str(),
        "run a tool",
    ];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);
    assert!(!stderr_text(&run_output).contains("Permission requested"));
    let run_json = parse_json_stdout(&run_output, "agent run --json");
    assert_eq!(
        run_json["status"],
        json!("permission"),
        "run JSON should report the permission status: {run_json}"
    );
    let agent_id = run_json["agentId"]
        .as_str()
        .expect("run JSON should include the agent id")
        .to_owned();

    // Nothing was auto-allowed: the daemon still reports the pending permission.
    let args = [
        "--json",
        "agent",
        "wait",
        agent_id.as_str(),
        "--timeout",
        "5",
    ];
    let wait_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&wait_output, &args);
    assert!(wait_output.stderr.is_empty());
    let wait_json = parse_json_stdout(&wait_output, "agent wait --json");
    assert_eq!(
        wait_json["message"],
        "Agent is waiting for permission: tool"
    );
    assert_eq!(
        wait_json["status"],
        json!("permission"),
        "the daemon should still show the permission pending: {wait_json}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_stop_interrupts_long_turn() {
    let Some(fake_claude) = require_fake_claude("agent_stop_interrupts_long_turn") else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("interrupt"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    // Canonicalize so the CLI process cwd (which the kernel reports with
    // symlinks resolved) matches the path stored for the agent.
    let workdir = workdir.canonicalize().expect("canonicalize agent workdir");
    let workdir_arg = workdir.to_string_lossy().into_owned();

    let run_home = home.path().to_path_buf();
    let run_workdir = workdir_arg.clone();
    let run_thread = thread::spawn(move || {
        let args = ["agent", "run", "--cwd", run_workdir.as_str(), "long task"];
        run_cli(run_home.as_path(), &args)
    });

    // Wait until the agent appears as running, then cancel the turn.
    let mut agent_id: Option<String> = None;
    let started = Instant::now();
    while started.elapsed() < COMMAND_TIMEOUT {
        let args = ["--json", "agent", "ls"];
        let list_output = run_cli_async(home.path(), &args, Some(workdir.clone())).await;
        if list_output.status.success() {
            let listed = parse_json_stdout(&list_output, "agent ls --json");
            if let Some(entry) = listed
                .as_array()
                .and_then(|entries| entries.first())
                .filter(|entry| entry["status"] == json!("running"))
            {
                agent_id = entry["id"].as_str().map(str::to_owned);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(agent_id) = agent_id else {
        panic!("agent never appeared as running in agent ls");
    };

    let args = ["agent", "stop", agent_id.as_str()];
    let stop_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&stop_output, &args);

    let run_output = run_thread.join().expect("agent run thread should finish");
    assert_success(&run_output, &["agent", "run"]);

    let args = [
        "--json",
        "agent",
        "wait",
        agent_id.as_str(),
        "--timeout",
        "5",
    ];
    let wait_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&wait_output, &args);
    let waited = parse_json_stdout(&wait_output, "agent wait --json");
    assert_eq!(
        waited["status"],
        json!("idle"),
        "the interrupted agent should become idle: {waited}"
    );

    shutdown_test_daemon(handle).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_ls_matches_symlinked_cwd() {
    let Some(fake_claude) = require_fake_claude("agent_ls_matches_symlinked_cwd") else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("stream"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    let run_link = home.path().join("agent-workdir-run-link");
    let list_link = home.path().join("agent-workdir-list-link");
    std::os::unix::fs::symlink(&workdir, &run_link).expect("create run cwd symlink");
    std::os::unix::fs::symlink(&workdir, &list_link).expect("create list cwd symlink");
    let run_link_arg = run_link.to_string_lossy().into_owned();

    let args = ["agent", "run", "--cwd", run_link_arg.as_str(), "say hello"];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);

    let args = ["--json", "agent", "ls"];
    let list_output = run_cli_async(home.path(), &args, Some(list_link)).await;
    assert_success(&list_output, &args);
    let listed = parse_json_stdout(&list_output, "agent ls --json");
    let entries = listed
        .as_array()
        .expect("agent ls --json should be an array");
    assert_eq!(
        entries.len(),
        1,
        "agent ls should resolve symlinked cwd aliases: {listed}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_send_forwards_source_agent_provenance() {
    let Some(fake_claude) = require_fake_claude("agent_send_forwards_source_agent_provenance")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("interrupt"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    let workdir_arg = workdir.to_string_lossy().into_owned();
    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        workdir_arg.as_str(),
        "--no-wait",
        "hold the turn open",
    ];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);
    let run = parse_json_stdout(&run_output, "agent run --json");
    let agent_id = run["agentId"]
        .as_str()
        .expect("run JSON should include the agent id")
        .to_owned();

    let args = [
        "--json",
        "agent",
        "send",
        agent_id.as_str(),
        "follow up",
        "--no-wait",
    ];
    let send_output = run_cli_with_env(home.path(), &args, &[("PASEO_AGENT_ID", "caller-agent")]);
    assert_success(&send_output, &args);
    let sent = parse_json_stdout(&send_output, "agent send --json");
    assert_eq!(
        sent["status"],
        json!("queued"),
        "agent-scoped sends should use provenance-aware queued delivery: {sent}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_wait_maps_stored_running_agent_to_idle_after_restart() {
    let Some(fake_claude) =
        require_fake_claude("agent_wait_maps_stored_running_agent_to_idle_after_restart")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config(&home, &fake_claude, Some("interrupt"));
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    let workdir_arg = workdir.to_string_lossy().into_owned();
    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        workdir_arg.as_str(),
        "--no-wait",
        "hold the turn open",
    ];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);
    let run = parse_json_stdout(&run_output, "agent run --json");
    let agent_id = run["agentId"]
        .as_str()
        .expect("run JSON should include the agent id")
        .to_owned();
    shutdown_test_daemon(handle).await;

    let handle = start_test_daemon(&home).await;
    let args = [
        "--json",
        "agent",
        "wait",
        agent_id.as_str(),
        "--timeout",
        "1",
    ];
    let wait_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&wait_output, &args);
    let waited = parse_json_stdout(&wait_output, "agent wait --json");
    assert_eq!(
        waited["status"],
        json!("idle"),
        "a stored-only running record should settle as idle after restart: {waited}"
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_timeout_starts_after_create_admission() {
    let Some(fake_claude) = require_fake_claude("agent_run_timeout_starts_after_create_admission")
    else {
        return;
    };
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_fake_claude_config_with_env(
        &home,
        &fake_claude,
        Some("initialize-delayed"),
        &[("PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS", "1250")],
    );
    let handle = start_test_daemon(&home).await;

    let workdir = home.path().join("agent-workdir");
    fs::create_dir_all(&workdir).expect("create agent working directory");
    let workdir_arg = workdir.to_string_lossy().into_owned();
    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        workdir_arg.as_str(),
        "--timeout",
        "1",
        "say hello",
    ];
    let run_output = run_cli_async(home.path(), &args, None).await;
    assert_success(&run_output, &args);
    let run = parse_json_stdout(&run_output, "agent run --json");
    assert_eq!(
        run["status"],
        json!("completed"),
        "the turn timeout should not consume the create admission delay: {run}"
    );

    shutdown_test_daemon(handle).await;
}

/// `agent run`, `agent send` and `agent wait` wait the way upstream 0.20.3's CLI does: one
/// `wait_for_finish_request`, whose reply alone ends the wait. Each test runs the CLI against an
/// in-test WebSocket host that emulates upstream frames (a legacy host without owned
/// subscriptions) on a free loopback port; the CLI's temporary home publishes that port. Nothing
/// starts a daemon or an agent, and every wait is bounded.
mod upstream_wait_for_finish {
    use std::process::Output;
    use std::sync::{Arc, Mutex};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    const AGENT_ID: &str = "agt_wait_for_finish";

    fn snapshot(id: &str, status: &str, pending_permissions: Value) -> Value {
        json!({
            "id": id, "provider": "claude", "cwd": "/repo", "model": null,
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
            "lastUserMessageAt": null, "status": status,
            "capabilities": {
                "supportsStreaming": true, "supportsSessionPersistence": true,
                "supportsDynamicModes": true, "supportsMcpServers": true,
                "supportsReasoningStream": true, "supportsToolInvocations": true
            },
            "currentModeId": null, "availableModes": [], "pendingPermissions": pending_permissions,
            "persistence": null, "title": null
        })
    }

    fn session(message: Value) -> Message {
        Message::text(json!({ "type": "session", "message": message }).to_string())
    }

    fn assistant_text(agent_id: &str, text: &str) -> Value {
        json!({
            "type": "agent_stream",
            "payload": {
                "agentId": agent_id,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "event": {
                    "type": "timeline",
                    "provider": "claude",
                    "item": { "type": "assistant_message", "text": text }
                }
            }
        })
    }

    fn tool_call(agent_id: &str) -> Value {
        json!({
            "type": "agent_stream",
            "payload": {
                "agentId": agent_id,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "event": {
                    "type": "timeline",
                    "provider": "claude",
                    "item": {
                        "type": "tool_call", "callId": "call-1", "name": "bash",
                        "status": "completed", "error": null,
                        "detail": { "type": "shell", "command": "ls", "output": "README.md" }
                    }
                }
            }
        })
    }

    fn agent_upsert(agent: Value) -> Value {
        json!({ "type": "agent_update", "payload": { "kind": "upsert", "agent": agent } })
    }

    fn wait_response(request_id: &str, status: &str, agent: Value, last_message: Value) -> Value {
        json!({
            "type": "wait_for_finish_response",
            "payload": {
                "requestId": request_id, "status": status, "final": agent,
                "error": null, "lastMessage": last_message
            }
        })
    }

    /// The requests the host received, in order.
    type Received = Arc<Mutex<Vec<Value>>>;

    /// Serves one CLI connection: answers the hello with a legacy `server_info`, then every
    /// request with the frames `respond` returns for it.
    async fn serve_one(
        listener: TcpListener,
        received: Received,
        provenance: Option<bool>,
        mut respond: impl FnMut(&Value) -> Vec<Message> + Send + 'static,
    ) {
        let (stream, _) = listener.accept().await.expect("accept the CLI connection");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("WebSocket upgrade");
        let mut helloed = false;
        while let Some(Ok(message)) = socket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let frame: Value =
                serde_json::from_str(text.as_str()).expect("JSON frame from the CLI");
            if !helloed {
                assert_eq!(frame["type"], json!("hello"), "the CLI says hello first");
                helloed = true;
                let mut server_info = json!({
                    "type": "status",
                    "payload": {
                        "status": "server_info", "serverId": "fake-upstream",
                        "hostname": "fake-upstream", "version": "0.20.3"
                    }
                });
                if let Some(enabled) = provenance {
                    server_info["payload"]["features"] = json!({"agentMessageProvenance": enabled});
                }
                if socket.send(session(server_info)).await.is_err() {
                    return;
                }
                continue;
            }
            let request = frame["message"].clone();
            received
                .lock()
                .expect("received lock")
                .push(request.clone());
            for reply in respond(&request) {
                if socket.send(reply).await.is_err() {
                    return;
                }
            }
        }
    }

    /// Starts the fake host on a free loopback port and publishes it as the daemon of `home`.
    async fn start_host(
        home: &TempDir,
        respond: impl FnMut(&Value) -> Vec<Message> + Send + 'static,
    ) -> (Received, tokio::task::JoinHandle<()>) {
        start_host_with_provenance(home, None, respond).await
    }

    async fn start_host_with_provenance(
        home: &TempDir,
        provenance: Option<bool>,
        respond: impl FnMut(&Value) -> Vec<Message> + Send + 'static,
    ) -> (Received, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake host");
        let address = listener
            .local_addr()
            .expect("fake host address")
            .to_string();
        paseo_core::acquire_pid_lock(
            home.path(),
            Some(address.as_str()),
            Some(u64::from(std::process::id())),
        )
        .expect("publish the fake host as the home's daemon");
        let received = Received::default();
        let task = tokio::spawn(serve_one(listener, received.clone(), provenance, respond));
        (received, task)
    }

    /// Runs the CLI with `--home home` and extra environment variables on a blocking thread.
    async fn run_cli(home: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Output {
        let home = home.path().to_path_buf();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        tokio::task::spawn_blocking(move || {
            let mut command = super::cli_command(&home);
            command.args(&args);
            for (key, value) in &env {
                command.env(key, value);
            }
            super::run_to_completion(command, &format!("paseo-rs {args:?}"))
        })
        .await
        .expect("CLI task")
    }

    fn stdout_json(output: &Output) -> Value {
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "paseo-rs should print JSON: {error}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    fn request_id(request: &Value) -> String {
        request["requestId"]
            .as_str()
            .expect("request carries a requestId")
            .to_owned()
    }

    fn wait_requests(received: &Received) -> Vec<Value> {
        received
            .lock()
            .expect("received lock")
            .iter()
            .filter(|request| request["type"] == json!("wait_for_finish_request"))
            .cloned()
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_send_checks_host_provenance_before_sending() {
        for (feature, sender) in [
            (None, "caller"),
            (Some(false), "caller"),
            (Some(true), " caller "),
            (None, "  "),
        ] {
            let home = tempfile::tempdir().unwrap();
            let (received, host) = start_host_with_provenance(&home, feature, |request| {
                match request["type"].as_str() {
                    Some("fetch_agent_request") => vec![session(json!({
                        "type": "fetch_agent_response",
                        "payload": {"requestId": request_id(request),
                            "agent": snapshot(AGENT_ID, "running", json!([])), "error": null}
                    }))],
                    Some("send_agent_message_request") => vec![session(json!({
                        "type": "send_agent_message_response",
                        "payload": {"requestId": request_id(request), "agentId": AGENT_ID,
                            "accepted": true, "error": null}
                    }))],
                    _ => Vec::new(),
                }
            })
            .await;
            let output = run_cli(
                &home,
                &["agent", "send", AGENT_ID, "hello", "--no-wait"],
                &[("PASEO_AGENT_ID", sender)],
            )
            .await;
            host.await.unwrap();
            let requests = received.lock().unwrap();
            if feature != Some(true) && !sender.trim().is_empty() {
                assert!(!output.status.success());
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr
                        .contains("Update the Paseo host to send messages with agent provenance."),
                    "{stderr}"
                );
                assert!(requests.is_empty(), "{requests:?}");
            } else {
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let send = requests
                    .iter()
                    .find(|r| r["type"] == "send_agent_message_request")
                    .unwrap();
                assert_eq!(
                    send["sourceAgentId"].as_str(),
                    (!sender.trim().is_empty()).then_some("caller")
                );
            }
        }
    }

    /// Upstream 0.20.3 can steer an agent-sourced message into the running Claude turn: the turn
    /// goes on without a second `turn_started` (`providers/claude/agent.test.ts:1707-1737`) and
    /// ends when that turn does. The send still finishes, because the daemon's wait reply says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_steered_into_the_running_turn_finishes_with_that_turn() {
        let home = tempfile::tempdir().expect("temporary CLI home");
        let (received, host) = start_host_with_provenance(&home, Some(true), |request| {
            match request["type"].as_str() {
                Some("fetch_agent_request") => vec![session(json!({
                    "type": "fetch_agent_response",
                    "payload": {
                        "requestId": request_id(request),
                        "agent": snapshot(AGENT_ID, "running", json!([])),
                        "error": null
                    }
                }))],
                Some("send_agent_message_request") => vec![
                    session(json!({
                        "type": "send_agent_message_response",
                        "payload": {
                            "requestId": request_id(request), "agentId": AGENT_ID,
                            "accepted": true, "error": null
                        }
                    })),
                    // The running turn takes the message: no `turn_started`, only its text and end.
                    session(assistant_text(AGENT_ID, "steered reply")),
                    session(json!({
                        "type": "agent_stream",
                        "payload": {
                            "agentId": AGENT_ID, "timestamp": "2026-01-01T00:00:02.000Z",
                            "event": { "type": "turn_completed", "provider": "claude" }
                        }
                    })),
                    session(agent_upsert(snapshot(AGENT_ID, "idle", json!([])))),
                ],
                Some("wait_for_finish_request") => vec![session(wait_response(
                    &request_id(request),
                    "idle",
                    snapshot(AGENT_ID, "idle", json!([])),
                    json!("steered reply"),
                ))],
                _ => Vec::new(),
            }
        })
        .await;

        let output = run_cli(
            &home,
            &[
                "--json",
                "agent",
                "send",
                AGENT_ID,
                "also check the tests",
                "--timeout",
                "4",
            ],
            &[("PASEO_AGENT_ID", "caller-agent")],
        )
        .await;
        let result = stdout_json(&output);
        assert_eq!(
            result["status"],
            json!("completed"),
            "the steered send finishes with the running turn: {result}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
        let waits = wait_requests(&received);
        assert_eq!(waits.len(), 1, "one wait request: {waits:?}");
        assert_eq!(waits[0]["agentId"], json!(AGENT_ID));
        assert_eq!(
            waits[0]["timeoutMs"],
            json!(4000),
            "the --timeout is the daemon-side wait limit"
        );
        host.abort();
    }

    fn workspace_created(request: &Value) -> Message {
        session(json!({
            "type": "workspace.create.response",
            "payload": {
                "requestId": request_id(request), "error": null, "setupTerminalId": null,
                "workspace": {
                    "id": "ws-local", "name": "demo", "projectId": "project",
                    "projectDisplayName": "demo", "projectRootPath": "/repo",
                    "workspaceDirectory": "/repo/sub", "projectKind": "git",
                    "workspaceKind": "local_checkout", "status": "done", "activityAt": null,
                    "gitRuntime": {"currentBranch": "main"}
                }
            }
        }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_preserves_remote_workspace_paths() {
        for path in [Some("repo"), Some("~/repo"), Some("."), None] {
            let home = tempfile::tempdir().unwrap();
            let cwd = home.path().canonicalize().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let received = Received::default();
            let host = tokio::spawn(serve_one(listener, received.clone(), None, |request| {
                match request["type"].as_str() {
                    Some("workspace.create.request") => vec![workspace_created(request)],
                    Some("agent.create.request") => vec![session(json!({
                        "type": "agent.create.response",
                        "payload": {"requestId": request_id(request),
                            "agent": snapshot(request["agentId"].as_str().unwrap(), "running", json!([])),
                            "error": null}
                    }))],
                    _ => Vec::new(),
                }
            }));
            let mut command = std::process::Command::new(crate::binary::paseo_rs());
            command
                .env("HOME", home.path())
                .env_remove("PASEO_HOME")
                .env_remove("PASEO_AGENT_ID")
                .env_remove("PASEO_WORKSPACE_ID")
                .env("PASEO_HOST", address)
                .current_dir(&cwd)
                .args(["agent", "run", "--no-wait"]);
            if let Some(path) = path {
                command.args(["--cwd", path]);
            }
            command.arg("hello");
            let output = super::run_to_completion(command, "remote agent run");
            assert!(output.status.success(), "{output:?}");
            host.await.unwrap();
            let requests = received.lock().unwrap();
            let workspace = requests
                .iter()
                .find(|r| r["type"] == "workspace.create.request")
                .unwrap();
            let expected = path.unwrap_or_else(|| cwd.to_str().unwrap());
            assert_eq!(workspace["source"]["path"], expected);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn import_distinguishes_disconnect_from_daemon_failure() {
        for disconnect in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let (_, host) = start_host(&home, move |request| {
                assert_eq!(request["type"], "import_agent_request");
                if disconnect {
                    vec![Message::Close(None)]
                } else {
                    vec![session(json!({
                        "type": "status",
                        "payload": {"status":"agent_create_failed", "requestId":request_id(request),
                            "error":"missing session"}
                    }))]
                }
            })
            .await;
            let output = run_cli(
                &home,
                &["--json", "import", "--provider", "claude", "thread"],
                &[],
            )
            .await;
            assert!(!output.status.success());
            host.await.unwrap();
            let error = serde_json::from_slice::<Value>(&output.stderr).unwrap();
            if disconnect {
                assert_eq!(error["error"]["code"], "DAEMON_CONNECTION_LOST");
            } else {
                assert_eq!(error["error"]["code"], "AGENT_IMPORT_FAILED");
                assert_eq!(
                    error["error"]["message"],
                    "Failed to import agent: missing session"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_creates_local_workspace_or_inherits_verified_caller() {
        for caller in [None, Some("wrong"), Some(AGENT_ID)] {
            let home = tempfile::tempdir().unwrap();
            let (received, host) = start_host(&home, |request| match request["type"].as_str() {
                Some("fetch_agent_request") => vec![session(json!({
                    "type": "fetch_agent_response",
                    "payload": {"requestId": request_id(request),
                        "agent": snapshot(AGENT_ID, "running", json!([])), "error": null}
                }))],
                Some("workspace.create.request") => vec![workspace_created(request)],
                Some("agent.create.request") => vec![session(json!({
                    "type": "agent.create.response",
                    "payload": {"requestId": request_id(request),
                        "agent": snapshot(request["agentId"].as_str().unwrap(), "running", json!([])),
                        "error": null}
                }))],
                _ => Vec::new(),
            }).await;
            let padded = format!(" {} ", caller.unwrap_or_default());
            let mut env = Vec::new();
            if caller.is_some() {
                env.push(("PASEO_AGENT_ID", padded.as_str()));
            }
            if caller == Some(AGENT_ID) {
                env.push(("PASEO_WORKSPACE_ID", "ignored"));
            }
            let output = run_cli(
                &home,
                &["agent", "run", "--no-wait", "--cwd", "/repo", "hello"],
                &env,
            )
            .await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            let requests = received.lock().unwrap();
            let mut requests = requests.iter().filter(|r| {
                matches!(
                    r["type"].as_str(),
                    Some(
                        "fetch_agent_request"
                            | "workspace.create.request"
                            | "fetch_workspaces_request"
                            | "agent.create.request"
                    )
                )
            });
            if let Some(id) = caller {
                let fetch = requests.next().unwrap();
                assert_eq!(fetch["type"], "fetch_agent_request");
                assert_eq!(fetch["agentId"], id);
            }
            if caller != Some(AGENT_ID) {
                let workspace = requests.next().unwrap();
                assert_eq!(workspace["type"], "workspace.create.request");
                assert_eq!(
                    workspace["source"],
                    json!({"kind":"directory", "path":"/repo"})
                );
                assert!(stderr.contains("Created workspace ws-local - demo (main)\nTip: pass --workspace <id> (or set PASEO_WORKSPACE_ID) to run in an existing workspace."));
            }
            let create = requests.next().unwrap();
            assert_eq!(create["type"], "agent.create.request");
            if caller == Some(AGENT_ID) {
                assert_eq!(create["callerAgentId"], AGENT_ID);
                assert!(create.get("workspaceId").is_none());
                assert_eq!(create["config"]["cwd"], "/repo");
            } else {
                assert!(create.get("callerAgentId").is_none());
                assert_eq!(create["workspaceId"], "ws-local");
                assert_eq!(create["config"]["cwd"], "/repo/sub");
            }
            host.abort();
        }
    }

    /// Upstream reports a created agent `initializing`, then `idle`, and dispatches the initial
    /// prompt only afterwards; `agent run` must not take that idle row for the end of the turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_does_not_finish_on_the_idle_row_before_the_first_turn() {
        let home = tempfile::tempdir().expect("temporary CLI home");
        let created_agent = Arc::new(Mutex::new(String::new()));
        let created = created_agent.clone();
        let (received, host) = start_host(&home, move |request| match request["type"].as_str() {
            Some("fetch_agents_request") => vec![session(json!({
                "type": "fetch_agents_response",
                "payload": {
                    "requestId": request_id(request),
                    "entries": [],
                    "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false }
                }
            }))],
            Some("workspace.create.request") => vec![workspace_created(request)],
            Some("agent.create.request") => {
                let agent_id = request["agentId"]
                    .as_str()
                    .expect("run mints the agent id")
                    .to_owned();
                *created.lock().expect("created lock") = agent_id.clone();
                vec![
                    session(json!({
                        "type": "agent.create.response",
                        "payload": {
                            "requestId": request_id(request),
                            "agent": snapshot(&agent_id, "initializing", json!([])),
                            "error": null
                        }
                    })),
                    session(agent_upsert(snapshot(&agent_id, "initializing", json!([])))),
                    session(agent_upsert(snapshot(&agent_id, "idle", json!([])))),
                ]
            }
            Some("wait_for_finish_request") => {
                let agent_id = request["agentId"].as_str().unwrap_or_default().to_owned();
                vec![
                    session(agent_upsert(snapshot(&agent_id, "running", json!([])))),
                    session(assistant_text(&agent_id, "the first turn's answer")),
                    session(agent_upsert(snapshot(&agent_id, "idle", json!([])))),
                    session(wait_response(
                        &request_id(request),
                        "idle",
                        snapshot(&agent_id, "idle", json!([])),
                        json!("the first turn's answer"),
                    )),
                ]
            }
            _ => Vec::new(),
        })
        .await;

        let workdir = tempfile::tempdir().expect("temporary run cwd");
        let workdir_arg = workdir.path().to_string_lossy().into_owned();
        let output = run_cli(
            &home,
            &[
                "--json",
                "agent",
                "run",
                "--cwd",
                workdir_arg.as_str(),
                "--timeout",
                "4",
                "answer the question",
            ],
            &[],
        )
        .await;
        let result = stdout_json(&output);
        assert_eq!(
            result["status"],
            json!("completed"),
            "run completes from the wait reply: {result}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(result.get("text").is_none(), "{result}");
        let agent_id = created_agent.lock().expect("created lock").clone();
        assert_eq!(result["agentId"], json!(agent_id));
        let waits = wait_requests(&received);
        assert_eq!(waits.len(), 1, "one wait request: {waits:?}");
        assert_eq!(waits[0]["agentId"], json!(agent_id));
        host.abort();
    }

    /// The wait reply can overtake streamed text. Neither source belongs in stdout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_omits_text_the_wait_reply_overtook() {
        const FINAL: &str = "The final answer is 42.";
        for json_mode in [false, true] {
            for streamed in ["", "The final"] {
                let home = tempfile::tempdir().expect("temporary CLI home");
                let (_received, host) =
                    start_host(&home, move |request| match request["type"].as_str() {
                        Some("fetch_agents_request") => vec![session(json!({
                            "type": "fetch_agents_response",
                            "payload": {
                                "requestId": request_id(request),
                                "entries": [],
                                "pageInfo": {
                                    "nextCursor": null, "prevCursor": null, "hasMore": false
                                }
                            }
                        }))],
                        Some("workspace.create.request") => vec![workspace_created(request)],
                        Some("agent.create.request") => {
                            let agent_id = request["agentId"].as_str().unwrap_or_default();
                            vec![session(json!({
                                "type": "agent.create.response",
                                "payload": {
                                    "requestId": request_id(request),
                                    "agent": snapshot(agent_id, "running", json!([])),
                                    "error": null
                                }
                            }))]
                        }
                        Some("wait_for_finish_request") => {
                            let agent_id = request["agentId"].as_str().unwrap_or_default();
                            let mut frames = Vec::new();
                            if !streamed.is_empty() {
                                frames.push(session(assistant_text(agent_id, streamed)));
                            }
                            frames.push(session(wait_response(
                                &request_id(request),
                                "idle",
                                snapshot(agent_id, "idle", json!([])),
                                json!(FINAL),
                            )));
                            // The held-back rest of the text, after the reply that ends the wait.
                            frames
                                .push(session(assistant_text(agent_id, &FINAL[streamed.len()..])));
                            frames
                        }
                        _ => Vec::new(),
                    })
                    .await;

                let workdir = tempfile::tempdir().expect("temporary run cwd");
                let workdir_arg = workdir.path().to_string_lossy().into_owned();
                let mut args = vec![
                    "agent",
                    "run",
                    "--cwd",
                    workdir_arg.as_str(),
                    "--timeout",
                    "4",
                    "answer the question",
                ];
                if json_mode {
                    args.insert(0, "--json");
                }
                let output = run_cli(&home, &args, &[]).await;
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let context = format!(
                    "json={json_mode} streamed={streamed:?}\nstdout:\n{stdout}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(output.status.success(), "run succeeds: {context}");
                if json_mode {
                    let result = stdout_json(&output);
                    assert_eq!(result["status"], json!("completed"), "{context}");
                    assert!(result.get("text").is_none(), "{context}");
                } else {
                    assert!(stdout.starts_with("AGENT ID"), "{context}");
                    assert_eq!(stdout.lines().count(), 2, "{context}");
                }
                assert!(!stdout.contains("The final"), "{context}");
                host.abort();
            }
        }
    }

    /// Tool calls must not expose either assistant message on stdout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_omits_messages_around_a_tool_call() {
        const OPENING: &str = "I'll inspect the files. ";
        const FINAL: &str = "The final answer is 42.";
        for json_mode in [false, true] {
            for streamed in ["", "The final"] {
                let home = tempfile::tempdir().expect("temporary CLI home");
                let (_received, host) =
                    start_host(&home, move |request| match request["type"].as_str() {
                        Some("fetch_agents_request") => vec![session(json!({
                            "type": "fetch_agents_response",
                            "payload": {
                                "requestId": request_id(request),
                                "entries": [],
                                "pageInfo": {
                                    "nextCursor": null, "prevCursor": null, "hasMore": false
                                }
                            }
                        }))],
                        Some("workspace.create.request") => vec![workspace_created(request)],
                        Some("agent.create.request") => {
                            let agent_id = request["agentId"].as_str().unwrap_or_default();
                            vec![session(json!({
                                "type": "agent.create.response",
                                "payload": {
                                    "requestId": request_id(request),
                                    "agent": snapshot(agent_id, "running", json!([])),
                                    "error": null
                                }
                            }))]
                        }
                        Some("wait_for_finish_request") => {
                            let agent_id = request["agentId"].as_str().unwrap_or_default();
                            let mut frames = vec![
                                session(assistant_text(agent_id, OPENING)),
                                session(tool_call(agent_id)),
                            ];
                            if !streamed.is_empty() {
                                frames.push(session(assistant_text(agent_id, streamed)));
                            }
                            frames.push(session(wait_response(
                                &request_id(request),
                                "idle",
                                snapshot(agent_id, "idle", json!([])),
                                json!(FINAL),
                            )));
                            // The held-back rest of the answer, after the reply that ends the wait.
                            frames
                                .push(session(assistant_text(agent_id, &FINAL[streamed.len()..])));
                            frames
                        }
                        _ => Vec::new(),
                    })
                    .await;

                let workdir = tempfile::tempdir().expect("temporary run cwd");
                let workdir_arg = workdir.path().to_string_lossy().into_owned();
                let mut args = vec![
                    "agent",
                    "run",
                    "--cwd",
                    workdir_arg.as_str(),
                    "--timeout",
                    "4",
                    "inspect the files",
                ];
                if json_mode {
                    args.insert(0, "--json");
                }
                let output = run_cli(&home, &args, &[]).await;
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let context = format!(
                    "json={json_mode} streamed={streamed:?}\nstdout:\n{stdout}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(output.status.success(), "run succeeds: {context}");
                if json_mode {
                    let result = stdout_json(&output);
                    assert_eq!(result["status"], json!("completed"), "{context}");
                    assert!(result.get("text").is_none(), "{context}");
                } else {
                    assert!(stdout.starts_with("AGENT ID"), "{context}");
                    assert_eq!(stdout.lines().count(), 2, "{context}");
                }
                assert!(!stdout.contains("The final"), "{context}");
                assert!(!stdout.contains(OPENING), "{context}");
                host.abort();
            }
        }
    }

    #[tokio::test]
    async fn wait_rejects_fractional_duration_before_connecting() {
        let home = tempfile::tempdir().unwrap();
        let output = run_cli(
            &home,
            &["--json", "agent", "wait", AGENT_ID, "--timeout", "1.5m"],
            &[],
        )
        .await;
        assert_eq!(output.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "INVALID_TIMEOUT");
        assert_eq!(error["error"]["message"], "Invalid timeout value");
    }

    #[tokio::test]
    async fn wait_timeout_uses_duration_and_resolved_id_even_when_preview_fails() {
        for (duration, seconds) in [("30s", 30), ("2m", 120)] {
            let home = tempfile::tempdir().unwrap();
            let (received, host) = start_host(&home, |request| match request["type"].as_str() {
                Some("wait_for_finish_request") => vec![session(wait_response(
                    &request_id(request),
                    "timeout",
                    snapshot(AGENT_ID, "running", json!([])),
                    Value::Null,
                ))],
                Some("fetch_agent_timeline_request") => vec![Message::Close(None)],
                _ => vec![],
            })
            .await;
            let output = run_cli(
                &home,
                &["--json", "agent", "wait", "agt_wait", "--timeout", duration],
                &[],
            )
            .await;
            host.await.unwrap();
            super::assert_success(&output, &["wait", duration]);
            assert_eq!(
                stdout_json(&output),
                json!({
                    "agentId": AGENT_ID, "status": "timeout",
                    "message": format!("Agent did not finish within {seconds} seconds. Run `paseo wait {AGENT_ID}` again to keep waiting.")
                })
            );
            assert_eq!(wait_requests(&received)[0]["timeoutMs"], seconds * 1000);
            let requests = received.lock().unwrap();
            let preview = requests.last().unwrap();
            assert_eq!(preview["agentId"], AGENT_ID);
            assert_eq!(preview["direction"], "tail");
            assert_eq!(preview["projection"], "projected");
            assert_eq!(preview["limit"], 0);
        }
    }

    #[tokio::test]
    async fn wait_preserves_target_and_connection_errors() {
        let home = tempfile::tempdir().unwrap();
        let args = ["--json", "agent", "wait", AGENT_ID];
        let output = run_cli(&home, &args, &[]).await;
        let result: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(result["error"]["code"], "DAEMON_NOT_RUNNING");

        // Close before the WebSocket handshake, unlike a disconnect during the wait RPC.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        paseo_core::acquire_pid_lock(
            home.path(),
            Some(&address),
            Some(u64::from(std::process::id())),
        )
        .unwrap();
        let host = tokio::spawn(async move {
            drop(listener.accept().await.unwrap());
        });
        let output = run_cli(&home, &args, &[]).await;
        host.await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        let result: Value = serde_json::from_slice(&output.stderr).unwrap();
        let error = &result["error"];
        assert_eq!(error["code"], "DAEMON_UNREACHABLE");
        assert!(
            !error["message"]
                .as_str()
                .unwrap()
                .starts_with("Failed to wait for agent: ")
        );
    }

    #[tokio::test]
    async fn wait_distinguishes_agent_error_missing_agent_and_transport_failure() {
        for case in ["error", "missing", "disconnect"] {
            let home = tempfile::tempdir().unwrap();
            let (_, host) = start_host(&home, move |request| {
                if case == "disconnect" {
                    return vec![Message::Close(None)];
                }
                let agent = if case == "missing" {
                    Value::Null
                } else {
                    snapshot(AGENT_ID, "error", json!([]))
                };
                let mut response = wait_response(&request_id(request), "error", agent, Value::Null);
                response["payload"]["error"] = json!("turn failed");
                vec![session(response)]
            })
            .await;
            let output = run_cli(&home, &["--json", "agent", "wait", AGENT_ID], &[]).await;
            host.await.unwrap();
            if case == "error" {
                super::assert_success(&output, &["wait"]);
                assert_eq!(
                    stdout_json(&output),
                    json!({"agentId": AGENT_ID, "status": "error", "message": "turn failed"})
                );
            } else {
                assert_eq!(output.status.code(), Some(1));
                let result: Value = serde_json::from_slice(&output.stderr).unwrap();
                let error = &result["error"];
                if case == "missing" {
                    assert_eq!(
                        error,
                        &json!({"code":"AGENT_NOT_FOUND", "message":format!("Agent not found: {AGENT_ID}"), "details":"Use `paseo ls` to list available agents"})
                    );
                } else {
                    assert_eq!(error["code"], "WAIT_FAILED");
                    assert!(
                        error["message"]
                            .as_str()
                            .unwrap()
                            .starts_with("Failed to wait for agent: ")
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_reports_the_permission_the_turn_waits_for() {
        let home = tempfile::tempdir().expect("temporary CLI home");
        let permission = json!([{
            "id": "perm-1", "provider": "claude", "name": "Bash", "kind": "tool",
            "title": "Run a command"
        }]);
        let (received, host) = start_host(&home, move |request| match request["type"].as_str() {
            Some("fetch_agent_request") => vec![session(json!({
                "type": "fetch_agent_response",
                "payload": {
                    "requestId": request_id(request),
                    "agent": snapshot(AGENT_ID, "idle", json!([])),
                    "error": null
                }
            }))],
            Some("send_agent_message_request") => vec![session(json!({
                "type": "send_agent_message_response",
                "payload": {
                    "requestId": request_id(request), "agentId": AGENT_ID,
                    "accepted": true, "error": null
                }
            }))],
            Some("wait_for_finish_request") => vec![session(wait_response(
                &request_id(request),
                "permission",
                snapshot(AGENT_ID, "running", permission.clone()),
                Value::Null,
            ))],
            _ => Vec::new(),
        })
        .await;

        let output = run_cli(
            &home,
            &[
                "--json",
                "agent",
                "send",
                AGENT_ID,
                "run the tool",
                "--timeout",
                "4",
            ],
            &[],
        )
        .await;
        super::assert_success(&output, &["send"]);
        let result = stdout_json(&output);
        assert_eq!(result["status"], "permission");
        assert_eq!(result["message"], "Agent is waiting for permission");
        assert!(output.stderr.is_empty());
        assert_eq!(wait_requests(&received).len(), 1);
        host.abort();
    }
}
