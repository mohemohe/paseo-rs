//! Exercise the desktop's real multiplexed connection, including independent label and
//! workspace subscriptions, against an isolated daemon with no external integrations.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::new_request_id;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::bridge::{
    BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, CatalogEvent, LabelOperation,
    WorkspaceAction as Action, WorkspaceActionEvent as Event, spawn,
};
use paseo_desktop::composer::NewAgentRequest;
use paseo_desktop::sidebar_model::{StatusBucket, effective_status};
use paseo_desktop::state::Workspace;
use paseo_protocol::{WorkspaceLabelColor, WorkspaceLabelDefinition};
use serde_json::json;
use tokio::time;

const TIMEOUT: Duration = Duration::from_secs(15);

#[track_caller]
fn wait_for<T>(bridge: &BridgeHandle, mut select: impl FnMut(BridgeEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let event = bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected a desktop bridge event");
        match event {
            BridgeEvent::WorkspaceCreateFailed { message }
            | BridgeEvent::AgentCreateFailed { message, .. }
            | BridgeEvent::Error { message, .. } => panic!("daemon error: {message}"),
            event => {
                if let Some(value) = select(event) {
                    return value;
                }
            }
        }
    }
}

/// The directory upsert/removal and the request result can arrive in either order.
#[track_caller]
fn apply(
    bridge: &BridgeHandle,
    action: Action,
    expected: Event,
    matches: impl Fn(&[Workspace]) -> bool,
) {
    bridge
        .commands
        .send(BridgeCommand::WorkspaceAction(action))
        .unwrap();
    let mut replied = false;
    let mut projected = false;
    wait_for(bridge, |event| {
        match event {
            BridgeEvent::WorkspaceAction(Event::Catalog(_)) => {}
            BridgeEvent::WorkspaceAction(reply) => {
                assert_eq!(reply, expected);
                replied = true;
            }
            BridgeEvent::Directory { workspaces } => projected = matches(&workspaces),
            _ => {}
        }
        (replied && projected).then_some(())
    });
}

async fn fixture(
    pr: bool,
) -> (
    tempfile::TempDir,
    paseo_daemon::DaemonHandle,
    BridgeHandle,
    String,
) {
    let fake = fake_claude::find().expect("required integration test fixture");
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
    // Preflight requires a known dirty state, which a non-Git directory cannot provide.
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "Initial commit"],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    let cwd = cwd.to_string_lossy().into_owned();
    std::fs::write(
        home.path().join("config.json"),
        json!({
            "daemon":{"listen":"0"},
            "agents":{"providers":{"claude":{"command":[fake],"env":{
                "PASEO_FAKE_CLAUDE_SCRIPT":"metrics","PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS":"0"
            }}}}
        })
        .to_string(),
    )
    .unwrap();
    let mut integrations = offline_daemon::integrations_for(home.path());
    if pr {
        use std::os::unix::fs::PermissionsExt;
        integrations.gh_program = home.path().join("gh");
        std::fs::write(&integrations.gh_program, r#"#!/bin/sh
case "$1 $2" in
 "api --hostname") exit 0;;
 "repo view") echo '{"owner":{"login":"Acme"},"name":"widgets","defaultBranchRef":{"name":"main"}}';;
 "pr list") echo '[{"number":7,"title":"Widgets","state":"OPEN","headRefName":"feature","baseRefName":"main","url":"https://github.com/Acme/widgets/pull/7"}]';;
 "api graphql") echo '{"data":{"repository":{"pullRequest":{"number":7,"headRefName":"feature","baseRefName":"main","isCrossRepository":false,"headRepositoryOwner":{"login":"Acme"}}}}}';;
 *) exit 1;;
esac
"#).unwrap();
        std::fs::set_permissions(
            &integrations.gh_program,
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let daemon = time::timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            integrations,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = spawn(
        BridgeOptions {
            home: home.path().into(),
            auto_start_daemon: false,
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            connect_timeout: Duration::from_secs(3),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    wait_for(&bridge, |event| match event {
        BridgeEvent::WorkspaceAction(features) => {
            assert_eq!(
                features,
                Event::Features {
                    labels: true,
                    pinning: true,
                    mark_unread: true,
                    undo: true,
                    archive_warnings: true,
                    local: true
                }
            );
            Some(())
        }
        _ => None,
    });
    (home, daemon, bridge, cwd)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn workspace_form_suggests_and_branches_from_a_selected_base() {
    create_from_ref(false, "main").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn workspace_form_checks_out_pull_request() {
    create_from_ref(true, "main").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn workspace_form_resolves_a_renamed_default_branch_before_selection() {
    create_from_ref(false, "trunk").await;
}

async fn create_from_ref(pr: bool, branch: &str) {
    use paseo_desktop::bridge::{BranchQuery, composer_test_channels};
    use rune::{Env, Key, KeyEvent, Runtime};
    let (home, daemon, bridge, cwd) = fixture(pr).await;
    let git = |path: &str, args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(path)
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
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    if branch != "main" {
        git(&cwd, &["branch", "-m", branch]);
    }
    let (expected_branch, tip) = if pr {
        let root = home.path().to_str().unwrap();
        git(root, &["clone", "--bare", "workspace", "widgets.git"]);
        git(root, &["clone", "widgets.git", "seed"]);
        let seed = format!("{root}/seed");
        git(&seed, &["commit", "--allow-empty", "-m", "PR head"]);
        let tip = git(&seed, &["rev-parse", "HEAD"]);
        let origin = format!("{root}/widgets.git");
        git(&origin, &["fetch", "../seed", "HEAD:refs/pull/7/head"]);
        git(&origin, &["update-ref", "refs/heads/feature", &tip]);
        // Discovery reads the configured URL. Git itself can only fetch from disk.
        let url = "https://github.com/Acme/widgets.git";
        git(&cwd, &["config", "protocol.https.allow", "never"]);
        git(&cwd, &["config", &format!("url.{origin}.insteadOf"), url]);
        git(&cwd, &["remote", "add", "origin", url]);
        assert_eq!(git(&cwd, &["remote", "get-url", "origin"]), origin);
        ("feature", tip)
    } else {
        git(&cwd, &["branch", "release"]);
        git(&cwd, &["commit", "--allow-empty", "-m", "advance HEAD"]);
        ("feature/ui", git(&cwd, &["rev-parse", "release"]))
    };
    bridge
        .commands
        .send(BridgeCommand::CreateWorkspace {
            project_id: None,
            path: cwd.clone(),
        })
        .unwrap();
    let directory = wait_for(&bridge, |event| match event {
        BridgeEvent::Directory { workspaces } if !workspaces.is_empty() => {
            Some(BridgeEvent::Directory { workspaces })
        }
        _ => None,
    });
    {
        let mut state = paseo_desktop::State::default();
        let (commands, outgoing) = std::sync::mpsc::channel();
        let (incoming, events) = std::sync::mpsc::channel();
        let poll = composer_test_channels(&mut state, commands, events);
        state.connection = paseo_desktop::state::ConnectionStatus::Connected {
            endpoint: daemon.local_addr().to_string(),
        };
        incoming.send(directory).unwrap();
        let mut rt = Runtime::new(
            state,
            paseo_desktop::view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.update(poll);
        rt.frame(0.0);
        rt.click("sidebar-new-workspace");
        rt.click("new-workspace-worktree");
        let forward = || {
            let command = outgoing
                .try_iter()
                .find(|cmd| {
                    matches!(
                        cmd,
                        BridgeCommand::Branch(_) | BridgeCommand::CreateForkAgent(..)
                    )
                })
                .expect("form request");
            bridge.commands.send(command.clone()).unwrap();
            command
        };
        let BridgeCommand::Branch(BranchQuery::DefaultBase { reply, .. }) = forward() else {
            panic!("expected default base query")
        };
        let deadline = Instant::now() + TIMEOUT;
        while reply.get().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        rt.update(poll);
        rt.frame(0.016);
        assert_eq!(reply.get(), Some(&Ok(Some(format!("refs/heads/{branch}")))));

        rt.click("new-workspace-ref");
        let BridgeCommand::Branch(BranchQuery::Suggestions { reply, .. }) = forward() else {
            panic!("expected branch suggestions")
        };
        while reply.get().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        rt.update(poll);
        rt.frame(0.016);
        if pr {
            rt.click("new-workspace-pr-tab-true");
            let BridgeCommand::Branch(BranchQuery::PullRequests { reply, query, .. }) = forward()
            else {
                panic!()
            };
            assert!(query.is_empty());
            while reply.get().is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            let items = reply.get().unwrap().as_ref().unwrap();
            assert_eq!(items[0].number, 7);
            rt.update(poll);
            rt.frame(0.016);
            rt.click("new-workspace-pr-7");
            rt.frame(0.016);
            assert!(rt.find("new-workspace-branch-name").is_none());
        } else {
            assert!(
                reply
                    .get()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .contains(&"refs/heads/release".to_owned())
            );
            assert!(rt.find("new-workspace-ref-release").is_some());
            rt.click("new-workspace-ref-release");
            rt.click("new-workspace-branch-name");
            rt.key(KeyEvent::from(Key::Text("feature/ui".into())));
            rt.frame(0.016);
            let BridgeCommand::Branch(BranchQuery::Validate { reply, .. }) = forward() else {
                panic!()
            };
            while reply.get().is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(reply.get(), Some(&Ok(())));
            rt.update(poll);
            rt.frame(0.016);
        }
        rt.click("composer");
        rt.key(KeyEvent::from(Key::Text("Reply once".into())));
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.016);
        let BridgeCommand::CreateForkAgent(request, _) = forward() else {
            panic!()
        };
        if pr {
            assert!(matches!(
                request.attachments.as_slice(),
                [paseo_protocol::AgentAttachment::ForgeChangeRequest { number: 7, .. }]
            ));
        }
    }
    let path = wait_for(&bridge, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .into_iter()
            .find(|w| w.branch.as_deref() == Some(expected_branch))
            .map(|w| w.path),
        _ => None,
    });
    assert_eq!(git(&path, &["branch", "--show-current"]), expected_branch);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), tip);
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn workspace_row_actions_reach_the_daemon_and_return_through_the_directory() {
    let (_home, daemon, bridge, cwd) = fixture(false).await;
    let send = |cmd| bridge.commands.send(cmd).unwrap();
    send(BridgeCommand::CreateWorkspace {
        project_id: None,
        path: cwd.clone(),
    });
    let id = wait_for(&bridge, |event| match event {
        BridgeEvent::WorkspaceCreated { workspace_id } => Some(workspace_id),
        _ => None,
    });
    apply(
        &bridge,
        Action::Rename {
            workspace_id: id.clone(),
            title: "改名".into(),
        },
        Event::Renamed {
            workspace_id: id.clone(),
            error: None,
        },
        |rows| {
            rows.iter()
                .any(|row| row.id == id && row.title.as_deref() == Some("改名"))
        },
    );
    let label = WorkspaceLabelDefinition {
        name: "Release".into(),
        color: WorkspaceLabelColor::Violet,
    };
    send(BridgeCommand::WorkspaceAction(Action::Label {
        workspace_id: id.clone(),
        label: label.clone(),
        assigned: true,
    }));
    let (mut catalog, mut assigned, mut projected) = (false, false, false);
    wait_for(&bridge, |event| {
        match event {
            BridgeEvent::WorkspaceAction(Event::Catalog(CatalogEvent::Snapshot(labels))) => {
                catalog = labels.contains(&label)
            }
            BridgeEvent::WorkspaceAction(reply) => {
                assert_eq!(
                    reply,
                    Event::Labelled {
                        workspace_id: id.clone(),
                        name: label.name.clone(),
                        result: Ok(vec![label.name.clone()])
                    }
                );
                assigned = true;
            }
            BridgeEvent::Directory { workspaces } => {
                projected = workspaces
                    .iter()
                    .any(|w| w.id == id && w.labels == ["Release"])
            }
            _ => {}
        }
        (catalog && assigned && projected).then_some(())
    });
    send(BridgeCommand::WorkspaceAction(Action::Preflight {
        workspace_id: id.clone(),
        cwd: cwd.clone(),
    }));
    wait_for(&bridge, |event| match event {
        BridgeEvent::WorkspaceAction(reply) => {
            assert_eq!(
                reply,
                Event::Preflight {
                    workspace_id: id.clone(),
                    result: Ok((false, 0))
                }
            );
            Some(())
        }
        _ => None,
    });
    let agent_id = new_request_id();
    send(BridgeCommand::CreateAgent(Box::new(NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id: id.clone(),
        draft_id: "draft:1".into(),
        agent_id: agent_id.clone(),
        cwd,
        model: Some("claude-opus-5-5".into()),
        mode_id: None,
        thinking_option_id: None,
        system_prompt: None,
        options: BTreeMap::new(),
        metadata: Default::default(),
        prompt: "Reply once".into(),
        images: vec![],
        attachments: vec![],
    })));
    wait_for(&bridge, |event| match event {
        BridgeEvent::Directory { workspaces }
            if workspaces.iter().any(|w| {
                w.id == id
                    && w.server_status == StatusBucket::Attention
                    && w.agents
                        .iter()
                        .any(|a| a.id == agent_id && a.requires_attention)
            }) =>
        {
            Some(())
        }
        _ => None,
    });
    for (unread, bucket) in [(false, StatusBucket::Done), (true, StatusBucket::Attention)] {
        apply(
            &bridge,
            Action::Read {
                workspace_id: id.clone(),
                unread,
            },
            Event::Read {
                workspace_id: id.clone(),
                unread,
                error: None,
            },
            |rows| {
                rows.iter().any(|w| {
                    w.id == id
                        && effective_status(w) == bucket
                        && w.agents
                            .iter()
                            .any(|a| a.id == agent_id && a.requires_attention == unread)
                })
            },
        );
    }
    apply(
        &bridge,
        Action::Archive {
            workspace_id: id.clone(),
            force: false,
        },
        Event::Archived {
            workspace_id: id.clone(),
            error: None,
        },
        |rows| rows.iter().all(|w| w.id != id),
    );
    apply(
        &bridge,
        Action::Undo {
            workspace_id: id.clone(),
        },
        Event::Undone {
            workspace_id: id.clone(),
            error: None,
        },
        |rows| {
            rows.iter().any(|w| {
                w.id == id
                    && w.title.as_deref() == Some("改名")
                    && w.labels == ["Release"]
                    && w.agents.iter().any(|a| a.id == agent_id)
            })
        },
    );
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn selected_checkout_projects_remote_availability() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "Initial commit"],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    let cwd = cwd.to_string_lossy().into_owned();
    let daemon = time::timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home.path()),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = spawn(
        BridgeOptions {
            home: home.path().into(),
            auto_start_daemon: false,
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            connect_timeout: Duration::from_secs(3),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    wait_for(&bridge, |event| {
        matches!(event, BridgeEvent::Directory { .. }).then_some(())
    });
    let send = |cmd| bridge.commands.send(cmd).unwrap();
    send(BridgeCommand::CreateWorkspace {
        project_id: None,
        path: cwd.clone(),
    });
    // A live status can precede WorkspaceCreated. An identical header reply
    // won't emit another directory, so retain the latest snapshot like the UI.
    let mut latest = Vec::new();
    let id = wait_for(&bridge, |event| match event {
        BridgeEvent::Directory { workspaces } => {
            latest = workspaces;
            None
        }
        BridgeEvent::WorkspaceCreated { workspace_id } => Some(workspace_id),
        _ => None,
    });
    send(BridgeCommand::PluginWorkspaceInput {
        theme: Default::default(),
        host_label: "Fixture host".into(),
        open_panels: Default::default(),
        workspace_id: id.clone(),
        workspace_name: "workspace".into(),
    });
    let remotes_for = |rows: &[Workspace]| {
        rows.iter()
            .find(|row| row.id == id)?
            .git
            .as_ref()?
            .sync_remotes
    };
    let remotes = remotes_for(&latest).unwrap_or_else(|| {
        wait_for(&bridge, |event| match event {
            BridgeEvent::Directory { workspaces } => remotes_for(&workspaces),
            _ => None,
        })
    });
    assert!(!remotes.pull && !remotes.push);
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn history_recovers_an_agentless_worktree_without_undo() {
    use paseo_client::{ClientIdentity, DaemonClient};
    use paseo_desktop::bridge::composer_test_channels;
    use paseo_desktop::state::{ConnectionStatus, State};
    use paseo_protocol::ClientType;
    use rune::{Env, Runtime};
    use std::path::Path;

    let (home, daemon, bridge, cwd) = fixture(false).await;
    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        TIMEOUT,
        &ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "recovery-creator"),
    )
    .await
    .unwrap();
    let create = serde_json::from_value(json!({
        "type":"workspace.create.request","requestId":"create",
        "source":{"kind":"worktree","cwd":cwd,"worktreeSlug":"topic"}
    }))
    .unwrap();
    let response = json!(client.request(create, "create").await.unwrap());
    let workspace = &response["payload"]["workspace"];
    let id = workspace["id"].as_str().expect("created worktree");
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert!(path.is_dir());
    wait_for(&bridge, |event| match event {
        BridgeEvent::Directory { workspaces } if workspaces.iter().any(|w| w.id == id) => Some(()),
        _ => None,
    });
    apply(
        &bridge,
        Action::Archive {
            workspace_id: id.into(),
            force: true,
        },
        Event::Archived {
            workspace_id: id.into(),
            error: None,
        },
        |rows| rows.iter().all(|w| w.id != id),
    );
    assert!(!path.exists());
    assert!(bridge.shutdown(Duration::from_secs(4)));

    // Start a fresh desktop so neither the archive batch nor Undo can supply the row.
    let handle = spawn(
        BridgeOptions {
            usage_reports: false,
            daemon_launcher: offline_daemon::launcher(),
            ..BridgeOptions::for_home(home.path(), false)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let mut state = State::default();
    let poll = composer_test_channels(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let wait = |rt: &mut Runtime<State>, ready: &dyn Fn(&Runtime<State>) -> bool| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            rt.update(poll);
            rt.frame(1.0 / 60.0);
            if ready(rt) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{:?} {:?}",
                rt.state.history,
                rt.state.visible_error
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut rt, &|rt| {
        matches!(rt.state.connection, ConnectionStatus::Connected { .. })
    });
    rt.click("sidebar-archive");
    let button = format!("command-center-archived-{id}-unarchive");
    wait(&mut rt, &|rt| rt.find(&button).is_some());
    assert!(rt.find("workspace-archived-toast-undo").is_none());

    // The repository may go offline between listing and inspection.
    let moved = home.path().join("offline");
    std::fs::rename(&cwd, &moved).unwrap();
    rt.click(&button);
    wait(&mut rt, &|rt| rt.find("sidebar-toast").is_some());
    assert!(rt.elements().iter().any(|el| {
        el.key.as_deref() == Some("sidebar-toast")
            && el.label.as_deref()
                == Some("The source repository needed to restore this worktree no longer exists.")
    }));
    assert!(!path.exists());
    std::fs::rename(&moved, &cwd).unwrap();
    rt.click(&button);
    wait(&mut rt, &|rt| {
        rt.state.workspaces.iter().any(|w| w.id == id) && rt.find(&button).is_none()
    });
    assert!(rt.find("command-center").is_some(), "restores in place");
    assert!(path.is_dir());
    assert!(path.join(".git").is_file());
    handle.commands.send(BridgeCommand::Shutdown).unwrap();
    handle.done.recv_timeout(Duration::from_secs(5)).unwrap();
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn label_manager_updates_inspects_and_deletes_on_the_host() {
    let (_home, daemon, bridge, path) = fixture(false).await;
    bridge
        .commands
        .send(BridgeCommand::CreateWorkspace {
            project_id: None,
            path,
        })
        .unwrap();
    let id = wait_for(&bridge, |event| match event {
        BridgeEvent::WorkspaceCreated { workspace_id } => Some(workspace_id),
        _ => None,
    });
    apply(
        &bridge,
        Action::Label {
            workspace_id: id.clone(),
            label: WorkspaceLabelDefinition {
                name: "Release".into(),
                color: WorkspaceLabelColor::Violet,
            },
            assigned: true,
        },
        Event::Labelled {
            workspace_id: id.clone(),
            name: "Release".into(),
            result: Ok(vec!["Release".into()]),
        },
        |rows| rows.iter().any(|w| w.id == id && w.labels == ["Release"]),
    );

    for (name, operation) in [
        (
            "Release",
            LabelOperation::Update {
                new_name: Some("Review".into()),
                color: Some(WorkspaceLabelColor::Teal),
            },
        ),
        ("Review", LabelOperation::Inspect),
        ("Review", LabelOperation::Delete),
    ] {
        bridge
            .commands
            .send(BridgeCommand::WorkspaceAction(Action::ManageLabel {
                name: name.into(),
                operation: operation.clone(),
            }))
            .unwrap();
        let mut replied = false;
        let mut catalog = operation == LabelOperation::Inspect;
        let mut projected = catalog;
        let deleting = operation == LabelOperation::Delete;
        wait_for(&bridge, |event| {
            match event {
                BridgeEvent::WorkspaceAction(Event::Catalog(CatalogEvent::Managed {
                    name: target,
                    operation: completed,
                    result,
                })) => {
                    assert_eq!(target, name);
                    assert_eq!(completed, operation);
                    assert_eq!(result, Ok(1));
                    replied = true;
                }
                BridgeEvent::WorkspaceAction(Event::Catalog(CatalogEvent::Snapshot(labels)))
                    if !catalog =>
                {
                    catalog = if deleting {
                        labels.is_empty()
                    } else {
                        labels
                            == [WorkspaceLabelDefinition {
                                name: "Review".into(),
                                color: WorkspaceLabelColor::Teal,
                            }]
                    };
                }
                BridgeEvent::Directory { workspaces } if !projected => {
                    projected = workspaces.iter().any(|w| {
                        w.id == id
                            && if deleting {
                                w.labels.is_empty()
                            } else {
                                w.labels == ["Review"]
                            }
                    });
                }
                _ => {}
            }
            (replied && catalog && projected).then_some(())
        });
    }
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
