//! CLI worktree flags: `workspace create --isolation worktree` and `agent run --new-workspace
//! worktree` against an in-process daemon with a temporary PASEO_HOME, a temporary git
//! repository, a port-0 listener, and the fake Claude CLI.

use crate::{binary, fake_claude};
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use paseo_core::paths::normalize_path_for_identity;
use paseo_core::workspace_provisioning::derive_short_alphanumeric_hash;
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tokio::time::{Duration, timeout};

const DAEMON_TIMEOUT: Duration = Duration::from_secs(8);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

fn write_fake_claude_config(home: &Path, fake_claude: &Path) {
    let config = json!({
        "agents": {
            "providers": {
                "claude": {
                    "command": [fake_claude.to_string_lossy()],
                    "env": { "PASEO_FAKE_CLAUDE_SCRIPT": "stream" },
                }
            }
        }
    });
    fs::write(home.join("config.json"), config.to_string()).expect("write test daemon config");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    fs::write(dir.join("README.md"), "root").expect("write README");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
}

fn expected_worktree_path(home: &Path, repo: &Path, slug: &str) -> String {
    let hash =
        derive_short_alphanumeric_hash(&normalize_path_for_identity(&repo.to_string_lossy()));
    normalize_path_for_identity(
        &home
            .join("worktrees")
            .join(hash)
            .join(slug)
            .to_string_lossy(),
    )
}

async fn start_test_daemon(home: &Path) -> DaemonHandle {
    timeout(
        DAEMON_TIMEOUT,
        start_daemon(DaemonConfig {
            paseo_home: home.to_path_buf(),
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

/// Runs the CLI off the runtime threads, which keep serving the in-process daemon.
async fn run_cli(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(binary::paseo_rs());
    command
        .arg("--home")
        .arg(home)
        .args(args)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_AGENT_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command.spawn().expect("spawn paseo-rs test binary");
    let id = child.id();
    let waited = timeout(
        COMMAND_TIMEOUT,
        tokio::task::spawn_blocking(move || child.wait_with_output()),
    )
    .await;
    match waited {
        Ok(joined) => joined
            .expect("CLI wait task should finish")
            .expect("collect paseo-rs output"),
        Err(_) => {
            let _ = Command::new("kill").arg(id.to_string()).status();
            panic!("paseo-rs {args:?} timed out")
        }
    }
}

fn json_stdout(output: &Output, args: &[&str]) -> Value {
    assert!(
        output.status.success(),
        "paseo-rs {args:?} should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("paseo-rs emits JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_create_worktree_isolation_creates_worktree() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    let handle = start_test_daemon(home.path()).await;

    let repo_arg = repo.path().to_string_lossy().into_owned();
    let args = [
        "--json",
        "workspace",
        "create",
        "--isolation",
        "worktree",
        "--path",
        repo_arg.as_str(),
        "--worktree-slug",
        "cli-wt",
    ];
    let created = json_stdout(&run_cli(home.path(), &args).await, &args);
    let expected = expected_worktree_path(home.path(), repo.path(), "cli-wt");
    assert_eq!(created["isolation"], json!("worktree"));
    assert_eq!(created["cwd"], json!(expected));
    assert_eq!(
        git(Path::new(&expected), &["branch", "--show-current"]),
        "cli-wt"
    );
    let id = created["workspaceId"].as_str().expect("workspace id");
    let args = ["--json", "workspace", "setup", id];
    assert_eq!(
        json_stdout(&run_cli(home.path(), &args).await, &args),
        json!({"workspaceId": id, "status": "started"})
    );

    let args = [
        "workspace",
        "create",
        "--isolation",
        "local",
        "--path",
        repo_arg.as_str(),
        "--mode",
        "checkout-branch",
    ];
    let output = run_cli(home.path(), &args).await;
    assert!(
        !output.status.success(),
        "local isolation rejects worktree flags"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Worktree options require --isolation worktree"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_run_new_worktree_workspace_runs_in_worktree() {
    let Ok(fake_claude) = fake_claude::find() else {
        eprintln!("skipping agent_run_new_worktree_workspace_runs_in_worktree: no fake Claude CLI");
        return;
    };
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let repo = tempfile::tempdir().expect("temp git repository");
    init_git_repo(repo.path());
    write_fake_claude_config(home.path(), &fake_claude);
    let handle = start_test_daemon(home.path()).await;

    let repo_arg = repo.path().to_string_lossy().into_owned();
    let args = [
        "--json",
        "agent",
        "run",
        "--cwd",
        repo_arg.as_str(),
        "--new-workspace",
        "worktree",
        "--worktree-slug",
        "run-wt",
        "say hello",
    ];
    let result = json_stdout(&run_cli(home.path(), &args).await, &args);
    let expected = expected_worktree_path(home.path(), repo.path(), "run-wt");
    assert_eq!(result["status"], json!("completed"));
    assert_eq!(result["cwd"], json!(expected));
    assert_eq!(
        git(Path::new(&expected), &["branch", "--show-current"]),
        "run-wt"
    );

    let args = [
        "agent",
        "run",
        "--cwd",
        repo_arg.as_str(),
        "--base",
        "main",
        "hi",
    ];
    let output = run_cli(home.path(), &args).await;
    assert!(
        !output.status.success(),
        "worktree flags need --new-workspace worktree"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Worktree options require --new-workspace worktree"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    shutdown_test_daemon(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_archive_preserves_directories_and_only_forces_dirty_worktrees_on_request() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let handle = start_test_daemon(home.path()).await;
    let home = home.path();
    let list = ["workspace", "ls", "--json"];

    let unspecified = ["workspace", "create", repo.path().to_str().unwrap()];
    let refused = run_cli(home, &unspecified).await;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("--isolation <local|worktree|managed> is required"),
        "{refused:?}"
    );

    for (slug, force) in [
        (None, false),
        (Some("clean"), false),
        (Some("remove"), true),
    ] {
        let mut create = vec![
            "workspace",
            "create",
            repo.path().to_str().unwrap(),
            "--json",
        ];
        if let Some(slug) = slug {
            create.extend(["--isolation", "worktree", "--worktree-slug", slug]);
        } else {
            create.extend(["--isolation", "local"]);
        }
        let created = json_stdout(&run_cli(home, &create).await, &create);
        let id = created["workspaceId"].as_str().unwrap();
        let cwd = Path::new(created["cwd"].as_str().unwrap());
        if force {
            fs::write(cwd.join("dirty"), "uncommitted").unwrap();
        }
        let contains_id = |rows: &Value| {
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| row["workspaceId"] == id)
        };
        assert!(contains_id(&json_stdout(
            &run_cli(home, &list).await,
            &list
        )));

        let mut args = vec!["workspace", "archive", id, "--json"];
        if force {
            let failed = run_cli(home, &args).await;
            assert_eq!(failed.status.code(), Some(1));
            assert_eq!(
                serde_json::from_slice::<Value>(&failed.stderr).unwrap(),
                json!({"error": {
                    "code": "WORKSPACE_ARCHIVE_BLOCKED",
                    "message": "Archive blocked:\n  - 1 file has uncommitted changes that will be deleted.\nNothing was changed. Re-run with --force to archive anyway.",
                }})
            );
            assert!(cwd.join("dirty").is_file());
            assert!(contains_id(&json_stdout(
                &run_cli(home, &list).await,
                &list
            )));
            args.push("--force");
        }
        let archived = json_stdout(&run_cli(home, &args).await, &args);
        assert!(!archived["archivedAt"].as_str().unwrap().is_empty());
        let expected = json!({
            "workspaceId": id,
            "status": "archived",
            "archivedAt": archived["archivedAt"],
            "removedDirectory": slug.is_some(),
        });
        assert_eq!(archived, expected);
        assert_eq!(cwd.exists(), slug.is_none());
        assert!(!contains_id(&json_stdout(
            &run_cli(home, &list).await,
            &list
        )));
    }

    let failed = run_cli(home, &["workspace", "archive", "missing", "--json"]).await;
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&failed.stderr).unwrap(),
        json!({"error": {
            "code": "WORKSPACE_ARCHIVE_FAILED",
            "message": "Workspace not found: missing",
        }})
    );
    shutdown_test_daemon(handle).await;
}
