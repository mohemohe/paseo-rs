//! Project menu actions through the desktop bridge and an isolated offline daemon.
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::prelude::*;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::bridge::{
    BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, ProjectAction, ProjectReply, spawn,
};
use paseo_desktop::sidebar_model::sidebar_groups;
use paseo_protocol::ProjectIconSource;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn project_actions_update_the_sidebar_and_preserve_the_directory() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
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

    let (reply, result) = ProjectReply::channel();
    send(BridgeCommand::RemoveProject { project_id, reply });
    result.recv_timeout(TIMEOUT).unwrap().unwrap();
    wait_sidebar(None);
    assert!(cwd.is_dir());
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
