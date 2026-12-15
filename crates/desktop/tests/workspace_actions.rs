//! Exercise the desktop's real multiplexed connection, including independent label and
//! workspace subscriptions, against an isolated daemon with no external integrations.
#[path = "support/fake_claude.rs"]
mod fake_claude;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::new_request_id;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::bridge::{
    BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, WorkspaceAction as Action,
    WorkspaceActionEvent as Event, spawn,
};
use paseo_desktop::composer::NewAgentRequest;
use paseo_desktop::sidebar_model::{StatusBucket, effective_status};
use paseo_desktop::state::Workspace;
use paseo_protocol::{WorkspaceLabelColor, WorkspaceLabelDefinition};
use serde_json::json;
use tokio::time;

#[path = "support/offline_daemon.rs"]
mod offline_daemon;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn workspace_row_actions_reach_the_daemon_and_return_through_the_directory() {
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
    let daemon = time::timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations(),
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
            daemon_integrations: offline_daemon::integrations(),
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
                    local: true
                }
            );
            Some(())
        }
        _ => None,
    });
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
            BridgeEvent::WorkspaceAction(Event::Catalog(labels)) => {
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
        workspace_id: id.clone(),
        draft_id: "draft:1".into(),
        agent_id: agent_id.clone(),
        cwd,
        model: Some("claude-opus-5-5".into()),
        mode_id: None,
        thinking_option_id: None,
        options: BTreeMap::new(),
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
            offline_daemon::integrations(),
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
            daemon_integrations: offline_daemon::integrations(),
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
