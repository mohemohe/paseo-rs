#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

use futures_util::StreamExt;
use paseo_daemon::start_daemon_with_integrations;
use serde_json::json;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::connect_async;

use super::transport::{connect_with_hello_message, receive_text, send_json, valid_hello};
use crate::workspace_rpc::{Client, offline};

#[tokio::test]
async fn clone_registers_project_after_disconnect_without_replying_to_sibling() {
    gated_clone(false).await;
}

#[tokio::test]
async fn shutdown_cancels_disconnected_clone_before_registration() {
    gated_clone(true).await;
}

async fn gated_clone(shutdown_before_release: bool) {
    let home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let (config, mut integrations) = offline(home.path());
    integrations.gh_program = home.path().join("fake-gh");
    // gh runs in targetDirectory. Bound the gate even if the test fails.
    fs::write(
        &integrations.gh_program,
        r#"#!/bin/sh
set -eu
test "$1 $2" = "repo clone"
touch started
tries=0
while [ ! -f release ]; do
    tries=$((tries + 1))
    [ "$tries" -lt 500 ] || exit 1
    sleep 0.02
done
mkdir "$4"
"#,
    )
    .unwrap();
    fs::set_permissions(&integrations.gh_program, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let addr = daemon.local_addr();
    let hello = valid_hello();
    let id = hello["clientId"].as_str().unwrap().to_owned();
    let mut requester = connect_with_hello_message(addr, hello).await;
    assert!(receive_text(&mut requester).await.contains("server_info"));
    let (socket, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let (mut sibling, _) =
        Client::hello(socket, id, None, Some(json!({"project_updates":true}))).await;

    send_json(
        &mut requester,
        json!({"type":"session","message":{
            "type":"project.github.clone.request","requestId":"clone",
            "repo":"owner/sample","cloneProtocol":"ssh","targetDirectory":parent.path()
        }}),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        while !parent.path().join("started").exists() {
            sleep(Duration::from_millis(10)).await;
        }
        requester.close(None).await.unwrap();
        while let Some(Ok(_)) = requester.next().await {}
    })
    .await
    .expect("requester torn down while gh is blocked");
    if shutdown_before_release {
        timeout(Duration::from_secs(5), daemon.shutdown())
            .await
            .expect("shutdown must not wait for gh")
            .unwrap();
        let registry = home.path().join("projects/projects.json");
        let before = fs::read(&registry).unwrap_or_default();
        fs::write(parent.path().join("release"), b"go").unwrap();
        timeout(Duration::from_secs(5), async {
            while !parent.path().join("sample").exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("blocking clone finished");
        sleep(Duration::from_millis(200)).await;
        assert_eq!(fs::read(registry).unwrap_or_default(), before);
        return;
    }
    fs::write(parent.path().join("release"), b"go").unwrap();

    // spawn_blocking can finish the clone even with an aborted handler. Only
    // the async continuation registers the project and publishes this event.
    let update = sibling.event("project.update").await;
    assert_eq!(
        update["project"]["projectRootPath"],
        json!(parent.path().join("sample"))
    );
    let listed = sibling
        .request(
            json!({"type":"project.list.request"}),
            "project.list.response",
        )
        .await;
    assert_eq!(
        listed["projects"][0]["projectId"],
        update["project"]["projectId"]
    );
    assert!(
        sibling
            .events
            .iter()
            .all(|event| event["payload"]["requestId"] != "clone"),
        "reply migrated to sibling: {:?}",
        sibling.events
    );
    daemon.shutdown().await.unwrap();
}
