//! A reconnect must resume the project list even when no live updates were delivered.
use super::project_actions::{spawn_bridge, start_daemon, wait_for};
use super::timeline_epochs::Relay;
use paseo_client::{
    ClientIdentity, DaemonClient, new_request_id, project_add_request, project_remove_request,
    project_rename_request,
};
use paseo_desktop::bridge::BridgeEvent;
use paseo_protocol::{ClientType, SessionOutboundMessage};
use serde_json::json;
use std::time::Duration;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(15);

async fn add(client: &mut DaemonClient, parent: &std::path::Path, name: &str) -> String {
    let path = parent.join(name);
    std::fs::create_dir(&path).unwrap();
    let id = new_request_id();
    let response = timeout(
        TIMEOUT,
        client.request(project_add_request(&id, &path.to_string_lossy()), &id),
    )
    .await
    .unwrap()
    .unwrap();
    let SessionOutboundMessage::ProjectAddResponse { payload } = response else {
        panic!("unexpected project add reply {response:?}");
    };
    payload.project.into_option().unwrap().project_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_applies_project_changes_over_the_committed_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let bridge_home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let daemon = start_daemon(home.path()).await;
    let address = daemon.local_addr().to_string();
    let mut writer = DaemonClient::connect(
        &address,
        home.path(),
        Duration::from_secs(3),
        &ClientIdentity::new(ClientType::Cli, "project-sync", "0", "project-sync-writer"),
    )
    .await
    .unwrap();
    let removed = add(&mut writer, parent.path(), "removed").await;
    let renamed = add(&mut writer, parent.path(), "before").await;
    let unchanged = add(&mut writer, parent.path(), "unchanged").await;

    let relay = Relay::start(address, false);
    let lists = relay.observe_project_lists();
    paseo_core::acquire_pid_lock(
        bridge_home.path(),
        Some(relay.address.as_str()),
        Some(u64::from(std::process::id())),
    )
    .unwrap();
    let bridge = spawn_bridge(bridge_home.path());
    let next = || lists.recv_timeout(TIMEOUT).expect("project.list frame");
    assert_eq!(next()["sync"], json!({}));
    let baseline = next();
    let sync = &baseline["payload"]["sync"];
    assert_eq!(sync["mode"], "snapshot");
    assert!(sync["generation"].is_string() && sync["headSeq"].is_u64());
    wait_for(&bridge, |event| match event {
        BridgeEvent::Projects { projects }
            if projects.iter().any(|p| p.id == removed)
                && projects
                    .iter()
                    .any(|p| p.id == renamed && p.name == "before")
                && projects.iter().any(|p| p.id == unchanged) =>
        {
            Some(())
        }
        _ => None,
    });

    relay.set_offline(true);
    let id = new_request_id();
    let response = timeout(
        TIMEOUT,
        writer.request(project_remove_request(&id, &removed, false), &id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(response, SessionOutboundMessage::ProjectRemoveResponse { payload } if payload.accepted)
    );
    let id = new_request_id();
    let response = timeout(
        TIMEOUT,
        writer.request(
            project_rename_request(&id, &renamed, Some("after".into())),
            &id,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(response, SessionOutboundMessage::ProjectRenameResponse { payload } if payload.accepted)
    );
    relay.set_offline(false);

    assert_eq!(
        next()["sync"],
        json!({"generation":sync["generation"], "afterSeq":sync["headSeq"]})
    );
    let changes = next();
    let payload = &changes["payload"];
    assert_eq!(payload["sync"]["mode"], "changes");
    assert_eq!(payload["sync"]["removals"][0]["id"], removed);
    assert_eq!(payload["projects"].as_array().unwrap().len(), 1);
    assert_eq!(payload["projects"][0]["projectId"], renamed);
    wait_for(&bridge, |event| match event {
        BridgeEvent::Projects { projects }
            if projects
                .iter()
                .any(|p| p.id == renamed && p.name == "after") =>
        {
            assert!(projects.iter().any(|p| p.id == unchanged));
            assert!(!projects.iter().any(|p| p.id == removed));
            Some(())
        }
        _ => None,
    });
    writer.close().await;
    assert!(bridge.shutdown(Duration::from_secs(4)));
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}
