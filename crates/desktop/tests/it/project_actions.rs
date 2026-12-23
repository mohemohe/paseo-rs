//! Project menu actions through the desktop bridge and an isolated offline daemon.
use crate::offline_daemon;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::prelude::*;
use paseo_core::agent_storage::{AgentStorage, StoredAgentRecord};
use paseo_core::registry::{RegistryPaths, WorkspaceRegistry};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon_with_integrations};
use paseo_desktop::bridge::{
    AddProjectAction, AddProjectResult, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions,
    ProjectAction, ProjectReply, spawn,
};
use paseo_desktop::sidebar_model::sidebar_groups;
use paseo_protocol::ProjectIconSource;
use tokio::time;

const TIMEOUT: Duration = Duration::from_secs(15);

#[track_caller]
pub(super) fn wait_for<T>(
    bridge: &BridgeHandle,
    mut select: impl FnMut(BridgeEvent) -> Option<T>,
) -> T {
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

async fn start(home: &std::path::Path) -> (DaemonHandle, BridgeHandle) {
    (start_daemon(home).await, spawn_bridge(home))
}

pub(super) async fn start_daemon(home: &std::path::Path) -> DaemonHandle {
    time::timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.into(),
                listen: "0".into(),
            },
            offline_daemon::integrations_for(home),
        ),
    )
    .await
    .unwrap()
    .unwrap()
}

pub(super) fn spawn_bridge(home: &std::path::Path) -> BridgeHandle {
    spawn(
        BridgeOptions {
            home: home.into(),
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
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn add_project_suggests_and_registers_empty_projects() {
    let home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let cwd = parent.path().join("recent");
    std::fs::create_dir(&cwd).unwrap();
    // Keep the fixture inside the daemon's rolling 30-day window.
    AgentStorage::new(home.path().join("agents"))
        .upsert(StoredAgentRecord::minimal(
            "recent",
            "claude",
            cwd.to_string_lossy(),
            "2099-01-01T00:00:00.000Z",
        ))
        .unwrap();
    let (daemon, bridge) = start(home.path()).await;
    wait_for(&bridge, |event| {
        matches!(event, BridgeEvent::Directory { .. }).then_some(())
    });
    let request = |action| {
        let (reply, result) = ProjectReply::channel();
        bridge
            .commands
            .send(BridgeCommand::AddProject { action, reply })
            .unwrap();
        result.recv_timeout(TIMEOUT).unwrap()
    };
    let AddProjectResult::Recent(recent) = request(AddProjectAction::Recent).unwrap() else {
        panic!("expected recent projects")
    };
    assert_eq!(recent.len(), 1);
    assert_eq!(std::path::Path::new(&recent[0].root_path), cwd);

    let register = |action, name: &str| {
        let AddProjectResult::Added(added) = request(action).unwrap() else {
            panic!("expected a project")
        };
        assert_eq!(added.name, name);
        wait_for(&bridge, |event| match event {
            BridgeEvent::Projects { projects } => sidebar_groups(&[], &projects)
                .projects
                .iter()
                .any(|project| project.key == added.id && project.name == name)
                .then_some(()),
            BridgeEvent::Directory { workspaces } => {
                assert!(workspaces.is_empty());
                None
            }
            BridgeEvent::WorkspaceCreated { .. } => panic!("unexpected workspace creation"),
            _ => None,
        });
        let registry = WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file);
        assert!(registry.list_all().unwrap().is_empty());
    };
    register(AddProjectAction::Add(recent[0].root_path.clone()), "recent");
    register(
        AddProjectAction::Create {
            parent_path: parent.path().to_string_lossy().into_owned(),
            name: "created".into(),
        },
        "created",
    );
    assert!(parent.path().join("created").is_dir());
    let missing = parent.path().join("missing").to_string_lossy().into_owned();
    assert!(
        matches!(request(AddProjectAction::Add(missing)), Err(error) if error.contains("Directory not found"))
    );
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn project_actions_update_the_sidebar_and_preserve_the_directory() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
    let (daemon, bridge) = start(home.path()).await;
    let mut projects = Vec::new();
    let mut workspaces = Vec::new();
    wait_for(&bridge, |event| {
        matches!(event, BridgeEvent::Directory { .. }).then_some(())
    });
    let send = |cmd| bridge.commands.send(cmd).unwrap();
    send(BridgeCommand::CreateWorkspace {
        project_id: None,
        path: cwd.to_string_lossy().into_owned(),
    });

    // Keep both projections across actions, including updates queued before the reply.
    let mut workspace_id = None;
    let mut wait_sidebar = |name: Option<&str>| {
        wait_for(&bridge, |event| {
            match event {
                BridgeEvent::WorkspaceCreated { workspace_id: id } => workspace_id = Some(id),
                BridgeEvent::Directory { workspaces: rows } => workspaces = rows,
                BridgeEvent::Projects { projects: rows } => projects = rows,
                _ => return None,
            }
            let id = workspace_id.as_ref()?;
            let groups = sidebar_groups(&workspaces, &projects);
            let Some(name) = name else {
                return (projects.is_empty()
                    && workspaces.is_empty()
                    && groups.projects.is_empty())
                .then_some(None);
            };
            let group = groups.projects.first()?;
            (group.name == name
                && group.workspaces.len() == 1
                && group.workspaces[0].id == *id
                && projects.iter().any(|p| p.id == group.key && p.name == name))
            .then(|| Some(group.key.clone()))
        })
    };
    let project_id = wait_sidebar(Some("workspace")).unwrap();
    let action = |action| {
        let (reply, result) = ProjectReply::channel();
        send(BridgeCommand::ProjectAction {
            project_id: project_id.clone(),
            action,
            reply,
        });
        result.recv_timeout(TIMEOUT).unwrap().unwrap()
    };
    action(ProjectAction::Rename(Some("Renamed".into())));
    wait_sidebar(Some("Renamed"));
    action(ProjectAction::Rename(Some(String::new())));
    wait_sidebar(Some("workspace"));

    let (reply, headers) = ProjectReply::channel();
    send(BridgeCommand::WatchProjectHeaders(reply));
    let wait_icon = |custom: bool| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let snapshot = headers
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let Some((revision, is_custom)) = snapshot.icon_state(&project_id)
                && is_custom == custom
            {
                if custom {
                    let revision = revision.unwrap();
                    assert!(
                        revision.starts_with("custom:") && !revision.starts_with("custom:none:")
                    );
                } else {
                    assert_eq!(revision, Some("automatic:none:v1"));
                }
                break;
            }
        }
    };
    wait_icon(false);
    assert_eq!(action(ProjectAction::GetIcon), None);
    // One black grayscale pixel.
    let png = BASE64_STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==").unwrap();
    action(ProjectAction::SetIcon(ProjectIconSource::Upload {
        data: BASE64_STANDARD.encode(&png),
    }));
    wait_icon(true);
    let fetched = action(ProjectAction::GetIcon).unwrap();
    assert_eq!(BASE64_STANDARD.decode(fetched).unwrap(), png);
    action(ProjectAction::SetIcon(ProjectIconSource::Automatic));
    wait_icon(false);
    assert_eq!(action(ProjectAction::GetIcon), None);

    // The settings check the project's workspaces first. Nothing would be lost here.
    send(BridgeCommand::HostProjectInspect {
        server_id: std::fs::read_to_string(home.path().join("server-id"))
            .unwrap()
            .trim()
            .to_owned(),
        project_id: project_id.clone(),
    });
    let checked = wait_for(&bridge, |event| match event {
        BridgeEvent::HostProjectInspected { result, .. } => Some(result),
        _ => None,
    });
    assert_eq!(checked, Ok(Vec::new()));

    let (reply, result) = ProjectReply::channel();
    send(BridgeCommand::RemoveProject {
        project_id,
        force: false,
        reply,
    });
    result.recv_timeout(TIMEOUT).unwrap().unwrap();
    wait_sidebar(None);
    assert!(cwd.is_dir());
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
