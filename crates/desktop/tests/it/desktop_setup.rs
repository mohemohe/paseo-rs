//! Worktree automation over the live desktop bridge, without an agent or external services.

use crate::offline_daemon;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient};
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::State;
use paseo_desktop::bridge::{self, BridgeCommand, BridgeOptions, SetupCommand};
use paseo_protocol::{ClientType, WorkspaceScriptLifecycle as Lifecycle, WorkspaceSetupStatus};
use rune::{Env, Runtime};
use serde_json::json;

const TIMEOUT: Duration = Duration::from_secs(15);

fn repository(root: &Path) {
    // Hold setup open until the desktop sees the first line. Completion must arrive live.
    fs::write(
        root.join("paseo.json"),
        json!({
            "worktree": {"setup": [
                "echo preparing; n=0; while [ ! -f proceed ]; do n=$((n+1)); [ $n -lt 600 ] || exit 1; sleep 0.05; done",
                "echo initialized"
            ]},
            "scripts": {"web": {"type":"service", "command":"exec sleep 60"}}
        }).to_string(),
    ).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "paseo.json"],
        &["commit", "-qm", "Initial commit"],
    ] {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn desktop_setup_progress_and_script_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    repository(repo.path());
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline_daemon::integrations_for(home.path()),
    )
    .await
    .unwrap();
    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        TIMEOUT,
        &ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "setup-creator"),
    )
    .await
    .unwrap();
    let create = serde_json::from_value(json!({
        "type":"workspace.create.request","requestId":"create",
        "source":{"kind":"worktree","cwd":repo.path(),"worktreeSlug":"topic"}
    }))
    .unwrap();
    let response = json!(client.request(create, "create").await.unwrap());
    let workspace = &response["payload"]["workspace"];
    let id = workspace["id"].as_str().expect("created worktree");
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());

    let handle = bridge::spawn(
        BridgeOptions {
            usage_reports: false,
            daemon_integrations: offline_daemon::integrations(),
            ..BridgeOptions::for_home(home.path(), false)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let mut wait = |ready: &dyn Fn(&State) -> bool| {
        let start = Instant::now();
        while !ready(&rt.state) {
            assert!(
                start.elapsed() < TIMEOUT,
                "desktop timeout: error={:?}, setup={:?}, scripts={:?}",
                rt.state.visible_error,
                rt.state.setup.snapshots.get(id),
                rt.state.setup.scripts.get(id)
            );
            rt.update(poll);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let send = |command| handle.commands.send(BridgeCommand::Setup(command)).unwrap();
    let lifecycle = |s: &State| {
        s.setup
            .scripts
            .get(id)?
            .iter()
            .find(|script| script.script_name == "web")
            .map(|script| script.lifecycle)
    };
    wait(&|s| lifecycle(s) == Some(Lifecycle::Stopped));
    send(SetupCommand::Observe(id.into()));
    wait(&|s| {
        s.setup.snapshots.get(id).is_some_and(|snapshot| {
            snapshot.status == WorkspaceSetupStatus::Running
                && snapshot
                    .detail
                    .commands
                    .first()
                    .is_some_and(|command| command.log.contains("preparing"))
        })
    });
    fs::write(path.join("proceed"), "").unwrap();
    wait(&|s| {
        s.setup.snapshots.get(id).is_some_and(|snapshot| {
            snapshot.status == WorkspaceSetupStatus::Completed
                && snapshot.detail.commands.len() == 2
                && snapshot.detail.commands[1].log.contains("initialized")
        })
    });
    send(SetupCommand::Start(id.into(), "web".into()));
    wait(&|s| lifecycle(s) == Some(Lifecycle::Running));
    send(SetupCommand::Stop(id.into(), "web".into()));
    wait(&|s| lifecycle(s) == Some(Lifecycle::Stopped));
    handle.commands.send(BridgeCommand::Shutdown).unwrap();
    handle.done.recv_timeout(TIMEOUT).unwrap();
    daemon.shutdown().await.unwrap();
}

#[test]
fn blocked_setup_shows_warning_and_run_failure_inline() {
    let mut state = State::default();
    let scene = paseo_desktop::spec()
        .scenes
        .iter()
        .find(|scene| scene.0 == "setup-completed")
        .unwrap()
        .1;
    scene(&mut state);
    let id = state.selected_workspace.clone();
    state.setup.snapshots.insert(id.clone(), serde_json::from_value(json!({
        "status":"blocked", "error":null,
        "blockedSource":{"kind":"change_request","forge":"github","number":91,"headRepository":"fork/project"},
        "detail":{"type":"worktree_setup","worktreePath":"/repo","branchName":"topic","commands":[],"log":""}
    })).unwrap());
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);
    assert!(rt.find("workspace-setup-blocked").is_some());
    assert!(rt.find("setup-run").is_some());
    assert!(rt.find("setup-run-error").is_none());
    // No bridge is attached to the headless scene. The failed send must allow retry.
    rt.click("setup-run");
    rt.frame(0.0);
    assert!(rt.find("setup-run-error").is_some());
    assert!(rt.find("workspace-setup-blocked").is_some());
    assert_eq!(
        rt.state.setup.snapshots[&id].status,
        WorkspaceSetupStatus::Blocked
    );
}
