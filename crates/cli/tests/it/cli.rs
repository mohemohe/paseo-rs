use crate::daemon::{shutdown_test_daemon, start_test_daemon};
use crate::{binary, test_paths};

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use paseo_core::acquire_pid_lock;
use serde_json::{Value, json};
use tempfile::TempDir;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

fn write_plugins_enabled_config(home: &TempDir) {
    fs::write(
        home.path().join("config.json"),
        json!({"version":1,"pluginsEnabled":true,"agents":{"providers":{"claude":{"enabled":false}}}}).to_string(),
    )
    .expect("write test config");
}

fn local_plugin_fixture() -> PathBuf {
    let path = test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    assert!(path.is_dir(), "local-plugin fixture should exist");
    path
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied plugin directory");
    for entry in fs::read_dir(source).expect("read plugin source directory") {
        let entry = entry.expect("read plugin source entry");
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type().expect("read plugin source file type");
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), target).expect("copy plugin source file");
        } else {
            panic!("plugin fixtures must not contain special files");
        }
    }
}

fn base_cli_command() -> Command {
    let mut command = Command::new(binary::paseo_rs());
    command
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn cli_command(home: &Path) -> Command {
    let mut command = base_cli_command();
    command.arg("--home").arg(home);
    command
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn wait_for_child(mut child: std::process::Child, description: &str) -> Output {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().expect("collect paseo-rs output"),
            Ok(None) => {}
            Err(error) => panic!("failed to wait for paseo-rs: {error}"),
        }
        if started.elapsed() >= COMMAND_TIMEOUT {
            let _ = child.kill();
            let output = child
                .wait_with_output()
                .expect("collect timed-out paseo-rs output");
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

fn run_command(command: &mut Command, description: &str) -> Output {
    let child = command.spawn().expect("spawn paseo-rs test binary");
    wait_for_child(child, description)
}

fn run_cli(home: &Path, args: &[&str]) -> Output {
    let mut command = cli_command(home);
    command.args(args);
    run_command(&mut command, &format!("paseo-rs {args:?}"))
}

async fn run_cli_async(home: &Path, args: &[&str]) -> Output {
    let home = home.to_path_buf();
    let args = args
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let arguments = args.iter().map(String::as_str).collect::<Vec<_>>();
        run_cli(&home, &arguments)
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

#[test]
fn daemon_status_without_daemon_reports_stopped() {
    let home = tempfile::tempdir().unwrap();
    let args = ["daemon", "status"];
    let output = run_cli(home.path(), &args);
    assert_success(&output, &args);
    let stdout = stdout_text(&output);
    assert!(stdout.contains("localDaemon: stopped"));
    assert!(stdout.contains("connectedDaemon: not_probed"));
    assert!(stdout.contains(&home.path().display().to_string()));
    assert!(!home.path().join("config.json").exists());
}

#[test]
fn empty_paseo_home_resolves_to_process_cwd() {
    let cwd = tempfile::tempdir().expect("create temporary process cwd");
    let cwd_path = cwd.path().canonicalize().expect("canonicalize process cwd");
    let mut command = base_cli_command();
    command
        .args(["daemon", "status"])
        .current_dir(&cwd_path)
        .env("PASEO_HOME", "");
    let output = run_command(
        &mut command,
        "paseo-rs daemon status with an empty PASEO_HOME",
    );
    assert_success(&output, &["daemon", "status"]);
    assert!(stdout_text(&output).contains(&format!("home: {}", cwd_path.display())));
}

#[test]
fn empty_home_flag_is_invalid() {
    let mut command = base_cli_command();
    command.args(["--home", "", "daemon", "status"]);
    let output = run_command(&mut command, "paseo-rs --home '' daemon status");
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr_text(&output);
    assert!(
        stderr.starts_with("Error: --home requires a non-empty value"),
        "missing target-invalid error message: {stderr}"
    );
}

#[test]
fn live_pid_lock_without_listen_waits_then_reports_not_ready() {
    let home = tempfile::tempdir().expect("create temporary paseo home");
    acquire_pid_lock(home.path(), None, Some(u64::from(std::process::id())))
        .expect("write a live pid lock without a listener");
    let status = run_cli(home.path(), &["daemon", "status"]);
    assert_success(&status, &["daemon", "status"]);
    assert!(stdout_text(&status).contains("localDaemon: not_ready"));
    assert!(stdout_text(&status).contains("connectedDaemon: not_probed"));
    let args = ["plugin", "ls"];
    let started = Instant::now();
    let output = run_cli(home.path(), &args);
    let elapsed = started.elapsed();
    assert_eq!(
        output.status.code(),
        Some(1),
        "plugin ls without a ready daemon should exit 1\nstdout:\n{}\nstderr:\n{}",
        stdout_text(&output),
        stderr_text(&output)
    );
    let stderr = stderr_text(&output);
    assert!(
        stderr.starts_with("Error: daemon pid ")
            && stderr.contains("remains running but is not ready"),
        "missing not-ready error message: {stderr}"
    );
    assert!(
        elapsed >= Duration::from_secs(1),
        "command should wait for daemon readiness instead of failing immediately: {elapsed:?}"
    );
}

#[test]
fn home_and_host_together_are_ambiguous() {
    let home = tempfile::tempdir().expect("create temporary paseo home");
    let args = ["--host", "127.0.0.1:1", "daemon", "status"];
    let output = run_cli(home.path(), &args);
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr_text(&output);
    assert!(
        stderr.starts_with("Error: Choose either --home or --host"),
        "missing ambiguity error message: {stderr}"
    );
}

#[test]
fn plugin_init_json_runs_without_daemon() {
    let home = TempDir::new().unwrap();
    let directory = home.path().join("hello-1");
    let args = ["plugin", "init", directory.to_str().unwrap(), "--json"];
    let output = run_cli(home.path(), &args);
    assert_success(&output, &args);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"id":"hello-1","directory":directory})
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(directory.join("paseo-plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["id"], "hello-1");
    assert_eq!(manifest["requirements"]["paseo"], ">=0.22.0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_git_plugin_installs_at_a_ref_and_updates_after_review() {
    let home = TempDir::new().unwrap();
    write_plugins_enabled_config(&home);
    let repo = home.path().join("repo");
    copy_directory(&local_plugin_fixture(), &repo);
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        stdout_text(&output).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "first"]);
    let first = git(&["rev-parse", "HEAD"]);
    let source = format!("file://{}", repo.display());

    let handle = start_test_daemon(&home).await;
    let run = async |args: &[&str]| run_cli_async(home.path(), args).await;
    let json = |output: &Output| serde_json::from_slice::<Value>(&output.stdout).unwrap();
    let install = ["--json", "plugin", "install", &source, "--ref", "main"];
    let installed = run(&install).await;
    fs::write(repo.join("NOTES.md"), "second").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "second"]);
    let second = git(&["rev-parse", "HEAD"]);
    let check = run(&["--json", "plugin", "update", "local-example", "--check"]).await;
    let unconfirmed = run(&["plugin", "update", "local-example"]).await;
    let updated = run(&["--json", "plugin", "update", "--all", "--yes"]).await;
    let missing = run(&["plugin", "update", "not-installed", "--check"]).await;
    shutdown_test_daemon(handle).await;

    assert_success(&installed, &install);
    assert_eq!(json(&installed)["installation"]["currentRevision"], *first);
    assert_success(&check, &["plugin", "update", "--check"]);
    assert_eq!(json(&check)[0]["outcome"], "update");
    assert_eq!(json(&check)[0]["target"]["commit"], *second);
    assert_eq!(unconfirmed.status.code(), Some(1));
    let stderr = stderr_text(&unconfirmed);
    assert!(stderr.contains(&format!("{first} → {second}")), "{stderr}");
    assert!(stderr.contains("rerun with --yes"), "{stderr}");
    assert_success(&updated, &["plugin", "update", "--all", "--yes"]);
    assert_eq!(json(&updated)[0]["outcome"], "updated");
    assert_eq!(
        json(&updated)[0]["plugin"]["installation"]["currentRevision"],
        *second
    );
    assert_eq!(missing.status.code(), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freshly_initialized_plugin_installs_without_manifest_changes() {
    let home = TempDir::new().unwrap();
    write_plugins_enabled_config(&home);
    let directory = home.path().join("hello-1");
    let path = directory.to_str().unwrap();
    let init = ["plugin", "init", path];
    assert_success(&run_cli_async(home.path(), &init).await, &init);

    let handle = start_test_daemon(&home).await;
    let install = ["plugin", "install", path];
    let output = run_cli_async(home.path(), &install).await;
    shutdown_test_daemon(handle).await;
    assert_success(&output, &install);
}

#[test]
fn a_plugin_is_required_offline_only_on_request() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.json");
    fs::write(
        &config,
        json!({"version":1,"plugins":{"demo":{"source":"directory","path":"/demo"}}}).to_string(),
    )
    .unwrap();
    let output = run_cli(home.path(), &["plugin", "require", "demo"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr_text(&output).contains("paseo plugin require demo --offline"));
    let saved = || -> Value {
        let config: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        config["plugins"]["demo"].clone()
    };
    for (command, required) in [("require", true), ("unrequire", false)] {
        let args = ["--json", "plugin", command, "demo", "--offline"];
        let output = run_cli(home.path(), &args);
        assert_success(&output, &args);
        let plugin: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            plugin,
            json!({"id":"demo","path":"/demo","enabled":true,"required":required})
        );
        assert_eq!(saved()["required"] == true, required);
    }
    let output = run_cli(home.path(), &["plugin", "require", "absent", "--offline"]);
    assert!(stderr_text(&output).contains("Plugin is not configured: absent"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_plugin_commands_use_the_running_daemon() {
    let home = tempfile::tempdir().expect("create temporary paseo home");
    write_plugins_enabled_config(&home);
    let handle = start_test_daemon(&home).await;
    let listen = handle.local_addr().to_string();

    let args = ["daemon", "status"];
    let status_output = run_cli_async(home.path(), &args).await;
    assert_success(&status_output, &args);
    let stdout = stdout_text(&status_output);
    assert!(
        stdout.contains("localDaemon: running"),
        "status should report running: {stdout}"
    );
    assert!(
        stdout.contains(&format!("listen: {listen}")),
        "status should report the bound listener {listen}: {stdout}"
    );

    let args = ["--json", "daemon", "status"];
    let json_status_output = run_cli_async(home.path(), &args).await;
    assert_success(&json_status_output, &args);
    let status_json: Value = serde_json::from_str(&stdout_text(&json_status_output))
        .expect("daemon status --json should be valid JSON");
    assert_eq!(status_json["running"], json!(true));
    assert!(status_json["tailscale"].is_object(), "{status_json}");
    assert!(status_json["extraListeners"].is_array(), "{status_json}");
    let mut rows = stdout.lines();
    for key in [
        "providers:",
        "tailscale:",
        "extraListeners:",
        "connectedDaemon:",
    ] {
        assert!(rows.any(|row| row.starts_with(key)), "{stdout}");
    }
    assert_eq!(status_json["listen"], json!(listen));
    assert!(
        status_json["serverInfo"]["serverId"].is_string(),
        "status JSON should include server_info serverId: {status_json}"
    );

    let missing = home.path().join("missing-plugin");
    let args = ["plugin", "install", missing.to_str().unwrap()];
    let output = run_cli_async(home.path(), &args).await;
    let stderr = stderr_text(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("PLUGIN_DIRECTORY_NOT_FOUND"), "{stderr}");
    assert!(
        stderr.contains("Plugin directory does not exist:"),
        "{stderr}"
    );

    let plugin_copy = home.path().join("copied-local-plugin");
    copy_directory(&local_plugin_fixture(), &plugin_copy);
    let plugin_path = plugin_copy.to_string_lossy().into_owned();
    let args = ["--json", "plugin", "install", plugin_path.as_str()];
    let install_output = run_cli_async(home.path(), &args).await;
    assert_success(&install_output, &args);

    let installed: Value = serde_json::from_slice(&install_output.stdout).unwrap();
    assert_eq!(installed["id"], "local-example");

    let args = ["--json", "plugin", "disable", "local-example"];
    let disabled = run_cli_async(home.path(), &args).await;
    assert_success(&disabled, &args);
    let disabled: Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled["id"], "local-example");
    assert_eq!(disabled["enabled"], false);

    let args = ["--json", "plugin", "enable", "local-example"];
    let enabled = run_cli_async(home.path(), &args).await;
    assert_success(&enabled, &args);
    let enabled: Value = serde_json::from_slice(&enabled.stdout).unwrap();
    assert_eq!(enabled["id"], "local-example");
    assert_eq!(enabled["enabled"], true);

    let args = ["--json", "plugin", "ls"];
    let list_output = run_cli_async(home.path(), &args).await;
    assert_success(&list_output, &args);
    let list_json: Value = serde_json::from_str(&stdout_text(&list_output))
        .expect("plugin ls --json should be valid JSON");
    assert_eq!(list_json, json!([enabled]));
    assert_eq!(list_json[0]["required"], false);

    let args = ["plugin", "ls"];
    let table = run_cli_async(home.path(), &args).await;
    assert_success(&table, &args);
    let stdout = stdout_text(&table);
    let header = stdout.lines().next().unwrap();
    assert_eq!(
        header.split_whitespace().collect::<Vec<_>>(),
        [
            "PLUGIN",
            "STATUS",
            "ENABLED",
            "REQUIRED",
            "SOURCE",
            "REVISION",
            "DIRECTORY",
            "ERROR"
        ]
    );

    let args = ["--json", "plugin", "logs", "local-example"];
    let logs_output = run_cli_async(home.path(), &args).await;
    assert_success(&logs_output, &args);
    let logs_json: Value = serde_json::from_str(&stdout_text(&logs_output))
        .expect("plugin logs --json should be valid JSON");
    assert!(logs_json.is_array(), "{logs_json}");

    for (command, required) in [("require", true), ("unrequire", false)] {
        let args = ["--json", "plugin", command, "local-example"];
        let output = run_cli_async(home.path(), &args).await;
        assert_success(&output, &args);
        let plugin: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(plugin["required"], required);
    }
    let args = ["plugin", "require", "local-example", "--offline"];
    let output = run_cli_async(home.path(), &args).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr_text(&output).contains("Daemon is running; omit --offline"));

    let args = ["--json", "plugin", "remove", "local-example"];
    let remove_output = run_cli_async(home.path(), &args).await;
    assert_success(&remove_output, &args);
    let removed: Value = serde_json::from_slice(&remove_output.stdout).unwrap();
    let mut expected = list_json[0].clone();
    expected["enabled"] = json!(false);
    expected["status"] = json!("disabled");
    assert_eq!(removed, expected);

    for action in ["ls", "remove"] {
        let args = ["plugin", action, "local-example"];
        let missing = run_cli_async(home.path(), &args).await;
        assert_eq!(missing.status.code(), Some(1));
        assert!(stderr_text(&missing).contains("Plugin is not configured: local-example"));
    }

    let source = format!("{}:copied-local-plugin", home.path().display());
    let args = ["plugin", "add", &source, "--id", "nested-example", "--json"];
    let output = run_cli_async(home.path(), &args).await;
    assert_success(&output, &args);
    let installed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(installed.get("requestId").is_none());
    assert_eq!(installed["id"], "nested-example");
    assert_eq!(
        Path::new(installed["path"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        plugin_copy.canonicalize().unwrap()
    );

    shutdown_test_daemon(handle).await;
}

#[test]
fn workspace_rename_validates_before_connecting() {
    let home = TempDir::new().unwrap();
    for (args, expected) in [
        (&[][..], "workspace-id"),
        (&["id", "name", "extra"], "extra"),
    ] {
        let output = run_cli(home.path(), &[&["workspace", "rename"][..], args].concat());
        assert!(!output.status.success());
        assert!(
            stderr_text(&output).contains(expected),
            "{args:?}: {}",
            stderr_text(&output)
        );
    }
    let missing = (
        "MISSING_TITLE",
        "Title cannot be empty",
        "Usage: paseo workspace rename <workspace-id> <title> | --reset",
    );
    let conflict = (
        "INVALID_OPTIONS",
        "--reset cannot be combined with a title",
        "Pass a title to rename the workspace, or --reset to revert to the derived name",
    );
    for (args, (code, message, details)) in [
        (&["id"][..], missing),
        (&["id", "  "], missing),
        (&["id", "name", "--reset"], conflict),
        (&["id", "--reset", ""], conflict),
    ] {
        let args = [&["workspace", "rename"][..], args].concat();
        let output = run_cli(home.path(), &args);
        assert!(!output.status.success());
        assert_eq!(
            stderr_text(&output).trim_end(),
            format!("Error: {message}\n{details}")
        );

        let output = run_cli(home.path(), &[&["--json"][..], &args].concat());
        assert!(!output.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stderr).unwrap(),
            json!({"error": {"code": code, "message": message, "details": details}})
        );
    }
}

#[tokio::test]
async fn project_ls_includes_empty_projects() {
    use paseo_core::registry::{
        ProjectKind, ProjectRegistry, RegistryPaths, create_project_record,
    };

    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let path = root.path().to_str().unwrap();
    let mut project = create_project_record(
        path.into(),
        ProjectKind::NonGit,
        "2026-01-01T00:00:00.000Z".into(),
    );
    project.custom_name = Some("Empty project".into());
    let id = project.project_id.clone();
    ProjectRegistry::new(RegistryPaths::new(home.path()).projects_file)
        .upsert(project)
        .unwrap();
    let daemon = start_test_daemon(&home).await;
    let args = ["project", "ls", "--json"];
    let output = run_cli_async(home.path(), &args).await;
    assert_success(&output, &args);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!([{
            "projectId": id, "name": "Empty project", "kind": "non_git", "path": path
        }])
    );
    let args = ["project", "ls"];
    let output = run_cli_async(home.path(), &args).await;
    assert_success(&output, &args);
    let table = stdout_text(&output);
    assert_eq!(
        table.split_whitespace().collect::<Vec<_>>(),
        [
            "PROJECT", "ID", "NAME", "KIND", "PATH", &id, "Empty", "project", "non_git", path
        ]
    );
    shutdown_test_daemon(daemon).await;
}

#[tokio::test]
async fn workspace_rename_and_reset() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let daemon = start_test_daemon(&home).await;
    let args = [
        "workspace",
        "create",
        root.path().to_str().unwrap(),
        "--isolation",
        "local",
        "--json",
    ];
    let output = run_cli_async(home.path(), &args).await;
    assert_success(&output, &args);
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    let id = created["workspaceId"].as_str().unwrap();
    for (arg, title) in [("  New title  ", Some("New title")), ("--reset", None)] {
        let args = ["workspace", "rename", id, arg, "--json"];
        let output = run_cli_async(home.path(), &args).await;
        assert_success(&output, &args);
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"workspaceId":id,"title":title})
        );
    }
    let output = run_cli_async(home.path(), &["workspace", "rename", "missing", "name"]).await;
    assert!(!output.status.success());
    assert!(
        stderr_text(&output).contains("Workspace not found"),
        "{}",
        stderr_text(&output)
    );
    shutdown_test_daemon(daemon).await;
}
