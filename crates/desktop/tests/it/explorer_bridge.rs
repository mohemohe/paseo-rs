//! Exercise the persistent control connection against an isolated, offline host.

use crate::offline_daemon;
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
    let downloads = tempfile::tempdir().unwrap();
    let destination = downloads.path().join("saved.txt");
    let contents = "Hello, 世界!\r\n";
    std::fs::write(checkout.path().join("two"), contents).unwrap();
    assert_eq!(
        request(
            Command::ExplorerDownload {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: "two".into(),
                generation: 50,
                destination: destination.clone(),
            },
            50
        ),
        ExplorerReply::Downloaded
    );
    assert_eq!(std::fs::read(destination).unwrap(), contents.as_bytes());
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
    std::fs::create_dir(checkout.path().join("needle")).unwrap();
    std::fs::write(checkout.path().join("needle/needle.txt"), "test").unwrap();
    let ExplorerReply::Matches(matches) = request(
        Command::ExplorerSearch {
            workspace: "test".into(),
            cwd: cwd.clone(),
            query: "needle".into(),
            generation: 8,
        },
        8,
    ) else {
        panic!("expected workspace search results");
    };
    use paseo_protocol::DirectorySuggestionKind;
    assert!(matches.iter().any(|entry| {
        entry.kind == DirectorySuggestionKind::Directory && entry.path == "needle"
    }));
    assert!(matches.iter().any(|entry| {
        entry.kind == DirectorySuggestionKind::File && entry.path == "needle/needle.txt"
    }));
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(repo.path())
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init"]);
    let tracked = repo.path().join("tracked.txt");
    std::fs::write(&tracked, "before\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-m", "initial"]);
    std::fs::write(tracked, "after\n").unwrap();
    std::fs::write(repo.path().join("new.txt"), "added\n").unwrap();
    let ExplorerReply::Changes(files) = request(
        Command::ExplorerChanges {
            workspace: "test".into(),
            cwd: repo.path().to_string_lossy().into_owned(),
            generation: 100,
        },
        100,
    ) else {
        panic!("expected uncommitted changes")
    };
    assert_eq!(files.len(), 2);
    let modified = files.iter().find(|f| f.path == "tracked.txt").unwrap();
    assert!(!modified.is_new && !modified.is_deleted);
    assert_eq!((modified.additions, modified.deletions), (1., 1.));
    assert!(files.iter().any(|f| f.is_new && f.path == "new.txt"));
    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
