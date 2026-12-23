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
            daemon_launcher: offline_daemon::launcher(),
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let next_until = |deadline: Instant| {
        bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    };
    let next = || next_until(deadline);
    loop {
        match next() {
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. }) => break,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) => {
                panic!("{reason}")
            }
            _ => {}
        }
    }
    let receive_until = |until| {
        loop {
            match next_until(until) {
                BridgeEvent::Explorer {
                    workspace,
                    generation,
                    result,
                    ..
                } => {
                    assert_eq!(workspace, "test");
                    break (generation, result.unwrap());
                }
                BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) => {
                    panic!("{reason}")
                }
                _ => {}
            }
        }
    };
    let receive = |expected: u64| {
        let (generation, result) = receive_until(deadline);
        assert_eq!(generation, expected);
        result
    };
    let request = |command: Command, expected: u64| {
        bridge.commands.send(command).unwrap();
        receive(expected)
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
    let destination = downloads.path().join("saved.bin");
    let block = vec![0xa5; 1024 * 1024];
    for (generation, contents, repeats) in [
        (50, "Hello, 世界!\r\n".as_bytes(), 1),
        (51, b"PK\x03\x04\x00\xff\xfe\x80\r\n".as_slice(), 1),
        (52, block.as_slice(), 65), // Above the session-only 64 MiB limit.
    ] {
        use std::io::{Read, Write};
        let mut source = std::fs::File::create(checkout.path().join("two")).unwrap();
        for _ in 0..repeats {
            source.write_all(contents).unwrap();
        }
        drop(source);
        assert_eq!(
            request(
                Command::ExplorerDownload {
                    workspace: "test".into(),
                    cwd: cwd.clone(),
                    path: "two".into(),
                    generation,
                    destination: destination.clone(),
                },
                generation
            ),
            ExplorerReply::Downloaded
        );
        let mut saved = std::fs::File::open(&destination).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = saved.metadata().unwrap().permissions().mode() & 0o777;
            if generation == 50 {
                let default = std::fs::File::create(downloads.path().join("default"))
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .permissions()
                    .mode();
                std::fs::remove_file(downloads.path().join("default")).unwrap();
                assert_eq!(mode, default & 0o644);
                saved
                    .set_permissions(std::fs::Permissions::from_mode(0o600))
                    .unwrap();
            } else {
                assert_eq!(mode, 0o600);
            }
        }
        let mut bytes = vec![0; contents.len()];
        for _ in 0..repeats {
            saved.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes, contents);
        }
        assert_eq!(saved.read(&mut bytes).unwrap(), 0);
        assert_eq!(std::fs::read_dir(downloads.path()).unwrap().count(), 1);
    }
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
    // A queued delete must follow the copy, but a listing can pass both.
    {
        let tree = tempfile::tempdir().unwrap();
        let source = tree.path().join("source");
        std::fs::create_dir(&source).unwrap();
        for i in 0..2048 {
            std::fs::write(source.join(i.to_string()), b"data").unwrap();
        }
        let cwd = tree.path().to_string_lossy().into_owned();
        bridge
            .commands
            .send(Command::ExplorerDuplicate {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: "source".into(),
                generation: 100,
            })
            .unwrap();
        bridge
            .commands
            .send(Command::ExplorerDelete {
                workspace: "test".into(),
                cwd: cwd.clone(),
                path: "source".into(),
                generation: 101,
            })
            .unwrap();
        let list_deadline = Instant::now() + Duration::from_secs(5);
        bridge
            .commands
            .send(Command::ExplorerList {
                workspace: "test".into(),
                cwd,
                path: ".".into(),
                generation: 102,
            })
            .unwrap();
        let mut listed = false;
        let mut copy = None;
        let mut deleted = false;
        for _ in 0..3 {
            match receive_until(if listed { deadline } else { list_deadline }) {
                (102, ExplorerReply::Listed(_)) if !listed => listed = true,
                (100, ExplorerReply::Duplicated(path)) if copy.is_none() => copy = Some(path),
                (101, ExplorerReply::Deleted) if copy.is_some() && !deleted => deleted = true,
                other => panic!("unexpected explorer reply: {other:?}"),
            }
        }
        let copy = copy.unwrap();
        assert!(!source.exists());
        let copy = tree.path().join(copy);
        assert_eq!(std::fs::read_dir(&copy).unwrap().count(), 2048);
        assert_eq!(std::fs::read(copy.join("2047")).unwrap(), b"data");
    }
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
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init"]);
    let tracked = repo.path().join("tracked.txt");
    std::fs::write(&tracked, "before\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-m", "initial"]);
    std::fs::write(&tracked, "after\n").unwrap();
    std::fs::write(repo.path().join("new.txt"), "added\n").unwrap();
    let ExplorerReply::Changes {
        files,
        diff_too_large: false,
        subscribed: true,
    } = request(
        Command::ExplorerChanges {
            workspace: "test".into(),
            cwd: repo.path().to_string_lossy().into_owned(),
            mode: paseo_protocol::CheckoutDiffMode::Uncommitted,
            base_ref: None,
            ignore_whitespace: false,
            generation: 100,
        },
        100,
    )
    else {
        panic!("expected uncommitted changes")
    };
    assert_eq!(files.len(), 2);
    let modified = files.iter().find(|f| f.path == "tracked.txt").unwrap();
    assert!(!modified.is_new && !modified.is_deleted);
    assert_eq!((modified.additions, modified.deletions), (1., 1.));
    assert!(
        modified.hunks[0]
            .lines
            .iter()
            .any(|line| line.content == "after")
    );
    assert!(files.iter().any(|f| f.is_new && f.path == "new.txt"));

    // Restore the tracked file without requesting a refresh. The unsolicited snapshot
    // must still include the unchanged, untracked file and its full diff.
    std::fs::write(&tracked, "before\n").unwrap();
    loop {
        let ExplorerReply::Changes {
            files,
            diff_too_large: false,
            subscribed: true,
        } = receive(100)
        else {
            panic!("expected live changes");
        };
        if files.iter().any(|file| file.path == "tracked.txt") {
            continue;
        }
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "new.txt");
        assert!(
            files[0].hunks[0]
                .lines
                .iter()
                .any(|line| line.content == "added")
        );
        break;
    }

    // A base branch that is missing is an error, not a diff against another one. The
    // subscription stays and shows the diff once the branch exists.
    bridge
        .commands
        .send(Command::ExplorerChanges {
            workspace: "test".into(),
            cwd: repo.path().to_string_lossy().into_owned(),
            mode: paseo_protocol::CheckoutDiffMode::All,
            base_ref: Some("base".into()),
            ignore_whitespace: false,
            generation: 200,
        })
        .unwrap();
    let next_base_diff = || {
        loop {
            if let BridgeEvent::Explorer {
                generation: 200,
                result,
                ..
            } = next()
            {
                break result;
            }
        }
    };
    assert_eq!(next_base_diff().unwrap_err(), "Revision not found: base");
    git(&["branch", "base"]);
    let ExplorerReply::Changes { files, .. } = next_base_diff().unwrap() else {
        panic!("expected changes since the base branch")
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "new.txt");
    assert!(bridge.shutdown(Duration::from_secs(4)));
    tokio::time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
