//! Exercise the persistent control connection against an isolated, offline host.

use crate::offline_daemon;
use base64::prelude::*;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::{
    bridge::{
        BridgeCommand as Command, BridgeEvent, BridgeOptions, FileBridgeEvent, FileOperation,
        FileReply, FileRequest, ProjectReply, spawn,
    },
    state::ConnectionStatus,
};
use paseo_protocol::FileVersion;
use paseo_protocol::FileWriteResult;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn file_tab_round_trip() {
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
    let path = "notes.txt";
    let disk = checkout.path().join(path);
    std::fs::write(&disk, "before\n").unwrap();
    let id = "file-tab-test";
    let (reply, events) = ProjectReply::channel();
    bridge.commands.send(Command::WatchFiles(reply)).unwrap();
    let next_file = || {
        events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    };
    let request = |generation, operation| {
        bridge
            .commands
            .send(Command::File(FileRequest {
                subscription_id: id.into(),
                generation,
                operation,
            }))
            .unwrap();
    };
    let reply = |expected| loop {
        match next_file() {
            FileBridgeEvent::Reply {
                subscription_id,
                generation,
                result,
            } => {
                assert_eq!(subscription_id, id);
                assert_eq!(generation, expected);
                break result.unwrap();
            }
            FileBridgeEvent::Update(_) => {}
        }
    };
    let read = |generation, subscribe| {
        request(
            generation,
            FileOperation::Read {
                cwd: cwd.clone(),
                path: path.into(),
                subscribe,
            },
        );
        let FileReply::Content(file) = reply(generation) else {
            panic!("expected text")
        };
        file
    };
    let original = read(1, true);
    assert_eq!(original.content.as_deref(), Some("before\n"));
    std::fs::write(&disk, "updated externally\n").unwrap();
    loop {
        match next_file() {
            FileBridgeEvent::Update(update) => {
                assert_eq!(update.subscription_id, id);
                if matches!(update.version, FileVersion::Ready { size, .. }
                    if size == "updated externally\n".len() as u64)
                {
                    break;
                }
            }
            other => panic!("{other:?}"),
        }
    }
    let latest = read(2, false);
    assert_eq!(latest.content.as_deref(), Some("updated externally\n"));
    let save = |generation, file: paseo_protocol::FileExplorerFile| {
        request(
            generation,
            FileOperation::Write {
                cwd: cwd.clone(),
                path: path.into(),
                content: "saved ✓\n".into(),
                expected_modified_at: file.modified_at,
                expected_revision: file.revision,
            },
        );
        reply(generation)
    };
    assert!(matches!(
        save(3, original),
        FileReply::Written(FileWriteResult::Conflict { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(&disk).unwrap(),
        "updated externally\n"
    );
    assert!(matches!(
        save(4, latest),
        FileReply::Written(FileWriteResult::Written { .. })
    ));
    assert_eq!(std::fs::read_to_string(&disk).unwrap(), "saved ✓\n");
    request(5, FileOperation::Close);
    let large = "x".repeat(2 * 1024 * 1024);
    std::fs::write(&disk, &large).unwrap();
    assert_eq!(read(6, true).content.as_deref(), Some(large.as_str()));
    request(7, FileOperation::Close);
    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

// An opaque 80x40 green PNG (the same fixture as timeline_images).
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAFAAAAAoCAIAAADmAupWAAAAS0lEQVR4nO3PAQkAIBDAQDsY3Wz2MYawP1iA3dr3jGp9PwAGBgYGBgYeE3A94HrA9YDrAdcDrgdcD7gecD3gesD1gOsB1wOuB1zvAY7sgo9DH0ZDAAAAAElFTkSuQmCC";

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn file_tab_reads_images_from_the_daemon() {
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
    let png = BASE64_STANDARD.decode(PNG).unwrap();
    std::fs::write(checkout.path().join("pixel.png"), &png).unwrap();
    let id = "file-image-test";
    let (reply, events) = ProjectReply::channel();
    bridge.commands.send(Command::WatchFiles(reply)).unwrap();
    let next_file = || {
        events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    };
    let request = |generation, operation| {
        bridge
            .commands
            .send(Command::File(FileRequest {
                subscription_id: id.into(),
                generation,
                operation,
            }))
            .unwrap();
    };
    let reply = |expected| loop {
        match next_file() {
            FileBridgeEvent::Reply {
                subscription_id,
                generation,
                result,
            } => {
                assert_eq!(subscription_id, id);
                assert_eq!(generation, expected);
                break result.unwrap();
            }
            FileBridgeEvent::Update(_) => {}
        }
    };
    request(
        1,
        FileOperation::Read {
            cwd,
            path: "pixel.png".into(),
            subscribe: true,
        },
    );
    let FileReply::Image(image) = reply(1) else {
        panic!("expected image")
    };
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.bytes, png);
    assert_eq!(image.size, png.len() as u64);
    request(2, FileOperation::Close);
    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
