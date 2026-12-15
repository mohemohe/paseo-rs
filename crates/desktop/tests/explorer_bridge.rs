//! Exercise the persistent control connection against an isolated, offline host.
#[path = "support/offline_daemon.rs"]
mod offline_daemon;

use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::{
    bridge::{BridgeCommand as Command, BridgeEvent, BridgeOptions, ExplorerReply, spawn},
    state::ConnectionStatus,
};
use paseo_protocol::FileExplorerEntryKind;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn explorer_round_trip() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let cwd = checkout.path().to_string_lossy().into_owned();
    let daemon = tokio::time::timeout(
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
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let next = || {
        bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    };
    loop {
        match next() {
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. }) => break,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) => {
                panic!("{reason}")
            }
            _ => {}
        }
    }
    let request = |command: Command, expected: u64| {
        bridge.commands.send(command).unwrap();
        loop {
            match next() {
                BridgeEvent::Explorer {
                    workspace,
                    generation,
                    result,
                    ..
                } => {
                    assert_eq!(workspace, "test");
                    assert_eq!(generation, expected);
                    break result.unwrap();
                }
                BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) => {
                    panic!("{reason}")
                }
                _ => {}
            }
        }
    };
    let listing = |generation| {
        let ExplorerReply::Listed(entries) = request(
            Command::ExplorerList {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: ".".into(),
                generation,
            },
            generation,
        ) else {
            panic!("expected listing")
        };
        entries.into_iter().map(|e| e.path).collect::<Vec<_>>()
    };
    assert!(listing(1).is_empty());
    assert_eq!(
        request(
            Command::ExplorerCreate {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: ".".into(),
                generation: 2,
                name: "one".into(),
                kind: FileExplorerEntryKind::File
            },
            2
        ),
        ExplorerReply::Created("one".into())
    );
    assert_eq!(listing(3), ["one"]);
    assert_eq!(
        request(
            Command::ExplorerRename {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: "one".into(),
                generation: 4,
                name: "two".into()
            },
            4
        ),
        ExplorerReply::Renamed("two".into())
    );
    assert_eq!(listing(5), ["two"]);
    assert_eq!(
        request(
            Command::ExplorerDelete {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: "two".into(),
                generation: 6
            },
            6
        ),
        ExplorerReply::Deleted
    );
    assert!(listing(7).is_empty());
    assert!(!checkout.path().join("two").exists());
    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
