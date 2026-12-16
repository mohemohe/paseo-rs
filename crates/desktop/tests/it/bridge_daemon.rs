//! Explorer downloads and daemon ownership across desktop windows.

use crate::offline_daemon;
use paseo_client::{DaemonClient, read_running_lock};
use paseo_daemon::DaemonConfig;
use paseo_desktop::{
    bridge::{BridgeCommand, BridgeEvent, BridgeOptions, ExplorerReply, spawn},
    i18n::{Lang, LangHandle},
    state::ConnectionStatus,
    test_support::{
        EXPLORER_DOWNLOAD_LIMIT, WindowRole, desktop_identity, execute_explorer, spawn_for_window,
    },
};
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn explorer_session_download_exceeds_inline_limit() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let daemon = paseo_daemon::start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.path().into(),
            listen: "0".into(),
        },
        offline_daemon::integrations(),
    )
    .await
    .unwrap();
    let mut client = DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        Duration::from_secs(5),
        &desktop_identity(),
    )
    .await
    .unwrap();

    // Above the daemon's 50 MiB inline cap, only the binary stream can succeed.
    let source = checkout.path().join("source.bin");
    std::fs::write(&source, [0xff, 0, 1]).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(source)
        .unwrap();
    file.set_len(51 * 1024 * 1024).unwrap();
    let destination = checkout.path().join("saved.bin");
    let command = BridgeCommand::ExplorerDownload {
        workspace: "test".into(),
        cwd: checkout.path().to_string_lossy().into_owned(),
        path: "source.bin".into(),
        generation: 1,
        destination: destination.clone(),
    };
    let lang = LangHandle::new(Lang::Ja);
    assert_eq!(
        execute_explorer(&mut client, &command, &lang).await,
        Ok(ExplorerReply::Downloaded)
    );
    let saved = std::fs::read(&destination).unwrap();
    assert_eq!(saved.len(), 51 * 1024 * 1024);
    assert_eq!(&saved[..3], &[0xff, 0, 1]);

    file.set_len(EXPLORER_DOWNLOAD_LIMIT + 1).unwrap();
    assert_eq!(
        execute_explorer(&mut client, &command, &lang)
            .await
            .unwrap_err(),
        "ファイルがダウンロード上限の64 MBを超えています"
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[test]
fn sidebar_project_bridge_shares_the_managed_daemon_without_owning_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"}}"#,
    )
    .unwrap();
    let connect = |role| {
        let bridge = spawn_for_window(
            BridgeOptions {
                daemon_integrations: offline_daemon::integrations(),
                usage_reports: false,
                ..BridgeOptions::for_home(home.path(), true)
            },
            Arc::new(|| {}),
            role,
            LangHandle::default(),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = bridge
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if let BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }) = event
            {
                return (bridge, endpoint);
            }
        }
    };
    let (primary, endpoint) = connect(WindowRole::Primary);
    let (project, other) = connect(WindowRole::Project);
    assert_eq!(other, endpoint);
    assert!(project.shutdown(Duration::from_secs(4)));
    assert_eq!(
        read_running_lock(home.path()).unwrap().listen.as_deref(),
        Some(endpoint.as_str())
    );
    assert!(primary.shutdown(Duration::from_secs(4)));
}

#[test]
fn desktop_owned_daemon_restarts_on_same_endpoint() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"}}"#,
    )
    .unwrap();
    let bridge = spawn(
        BridgeOptions {
            daemon_integrations: offline_daemon::integrations(),
            usage_reports: false,
            ..BridgeOptions::for_home(home.path(), true)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let handshake = || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut id = None;
        loop {
            match bridge
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap()
            {
                BridgeEvent::ServerInfo(info) => id = Some(info.server_id),
                BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }) => {
                    return (id.unwrap(), endpoint);
                }
                BridgeEvent::DaemonRestart {
                    result: Err(message),
                    ..
                } => panic!("{message}"),
                _ => {}
            }
        }
    };
    let first = handshake();
    bridge
        .commands
        .send(BridgeCommand::RestartDaemon {
            server_id: first.0.clone(),
            kill_terminals: false,
        })
        .unwrap();
    assert_eq!(handshake(), first);
    assert!(bridge.shutdown(Duration::from_secs(4)));
}
