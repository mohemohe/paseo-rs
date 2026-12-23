use crate::workspace_rpc::{Client, start};
use paseo_protocol::DiffErrorCode;
use paseo_protocol::binary_frames::{DiffBody, DiffFrame, decode_diff_frame};
use serde_json::{Value, json};
use std::{fs, process::Command, time::Duration};
use tokio::time::timeout;

const UPDATE: &str = "checkout_diff_update";

fn assert_snapshot(payload: &Value, content: &str) {
    assert_eq!(payload.get("error"), Some(&Value::Null), "{payload}");
    let files = payload["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{payload}");
    assert_eq!(files[0]["path"], "a.txt");
    assert_eq!(files[0]["hunks"][0]["lines"][1]["content"], content);
    assert_eq!(files[1]["path"], "b.txt");
}

fn staged_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path().canonicalize().unwrap();
    let file = cwd.join("a.txt");
    fs::write(&file, "first\n").unwrap();
    fs::write(cwd.join("b.txt"), "unchanged\n").unwrap();
    for args in [
        ["init", "-q", "-b", "main"],
        ["add", "--", "a.txt", "b.txt"],
    ] {
        let status = Command::new("git")
            .current_dir(&cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    repo
}

#[tokio::test]
async fn legacy_diff_stream_sends_full_snapshots_until_unsubscribe() {
    let home = tempfile::tempdir().unwrap();
    let repo = staged_repo();
    let cwd = repo.path().canonicalize().unwrap();
    let file = cwd.join("a.txt");
    let daemon = start(home.path()).await;
    let (mut client, _) =
        Client::connect_with_options(&daemon, Some(json!(["workspace.read"])), false).await;
    let compare = json!({"mode":"uncommitted"});
    let initial = client
        .request(
            json!({"type":"subscribe_checkout_diff_request","cwd":cwd,"compare":compare}),
            "subscribe_checkout_diff_response",
        )
        .await;
    assert!(client.events.iter().all(|event| event["type"] != UPDATE));
    let id = initial["subscriptionId"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_eq!(initial["cwd"], json!(cwd));
    assert_snapshot(&initial, "first");

    fs::write(&file, "second\n").unwrap();
    let update = timeout(Duration::from_secs(12), client.event(UPDATE))
        .await
        .expect("diff update after working tree edit");
    assert_eq!(update["subscriptionId"], id);
    assert_eq!(update["cwd"], json!(cwd));
    assert!(update.get("requestId").is_none());
    assert_snapshot(&update, "second");

    client
        .send_session(json!({"type":"unsubscribe_checkout_diff_request","subscriptionId":id}))
        .await;
    fs::write(&file, "third\n").unwrap();
    // A one-shot read confirms the edit is visible and the connection is still live.
    let current = client
        .request(
            json!({"type":"checkout.diff.get.request","cwd":cwd,"compare":compare}),
            "checkout.diff.get.response",
        )
        .await;
    assert_snapshot(&current, "third");
    assert!(
        timeout(Duration::from_secs(2), client.event(UPDATE))
            .await
            .is_err()
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn ignored_writes_do_not_starve_tracked_edits() {
    let home = tempfile::tempdir().unwrap();
    let repo = staged_repo();
    let cwd = repo.path().canonicalize().unwrap();
    fs::write(cwd.join(".git/info/exclude"), "/service.log\n").unwrap();
    let daemon = start(home.path()).await;
    let (mut client, _) =
        Client::connect_with_options(&daemon, Some(json!(["workspace.read"])), false).await;
    let compare = json!({"mode":"uncommitted"});
    let initial = client
        .request(
            json!({"type":"subscribe_checkout_diff_request","cwd":cwd,"compare":compare}),
            "subscribe_checkout_diff_response",
        )
        .await;
    assert_snapshot(&initial, "first");
    fs::write(cwd.join("a.txt"), "second\n").unwrap();
    // Keep the checkout busy until delivery. Allow two seconds beyond the
    // three-second debounce cap for native event delivery and Git.
    let noise = async {
        loop {
            fs::write(cwd.join("service.log"), "busy").unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let update = tokio::select! {
        result = timeout(Duration::from_secs(5), client.event(UPDATE)) => {
            result.expect("tracked edit starved by ignored writes")
        }
        _ = noise => unreachable!(),
    };
    assert_eq!(update["subscriptionId"], initial["subscriptionId"]);
    assert_snapshot(&update, "second");

    // An ignored write alone must not produce an identical snapshot.
    fs::write(cwd.join("service.log"), "done").unwrap();
    assert!(
        timeout(Duration::from_secs(2), client.event(UPDATE))
            .await
            .is_err()
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

/// Reads one whole diff revision on `slot`: its number, `Begin`, bodies and `End`.
async fn revision(client: &mut Client, slot: u8) -> (u64, DiffFrame, Vec<DiffBody>, DiffFrame) {
    let mut begin = None;
    let mut bodies = Vec::new();
    loop {
        let bytes = timeout(Duration::from_secs(12), client.binary())
            .await
            .expect("diff frame");
        let (frame_slot, revision, frame) = decode_diff_frame(&bytes).unwrap();
        assert_eq!(frame_slot, slot);
        match frame {
            DiffFrame::Begin { .. } => begin = Some(frame),
            DiffFrame::Bodies { files } => bodies.extend(files),
            DiffFrame::End { .. } => return (revision, begin.unwrap(), bodies, frame),
        }
    }
}

const COMPLETE: DiffFrame = DiffFrame::End {
    diff_too_large: false,
    omitted: Vec::new(),
    error: None,
};

#[tokio::test]
async fn diff_revisions_carry_only_the_files_that_changed() {
    let home = tempfile::tempdir().unwrap();
    let repo = staged_repo();
    let cwd = repo.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let (mut client, info) =
        Client::connect_with_options(&daemon, Some(json!(["workspace.read"])), true).await;
    assert_eq!(info["features"]["diffSubscription"], true);
    let subscribe = |base: Value, head: Value| json!({"type":"diff.subscribe.request","cwd":cwd,"base":base,"head":head});
    let head = json!({"kind":"rev","rev":"HEAD"});
    let worktree = json!({"kind":"worktree"});
    let response = client
        .request(
            subscribe(head.clone(), worktree.clone()),
            "diff.subscribe.response",
        )
        .await;
    assert_eq!(response["error"], Value::Null);
    let slot = u8::try_from(response["slot"].as_u64().unwrap()).unwrap();
    let id = response["subscriptionId"].as_str().unwrap().to_owned();

    let (first, begin, bodies, end) = revision(&mut client, slot).await;
    let DiffFrame::Begin {
        base_revision,
        base_sha,
        entries,
        ..
    } = begin
    else {
        unreachable!()
    };
    assert_eq!(
        (base_revision, base_sha.as_str()),
        (0, "4b825dc642cb6eb9a060e54bf8d69288fbee4904")
    );
    assert!(entries.iter().all(|entry| entry.body));
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0].hunks[0].lines[1].content, "first");
    assert_eq!(end, COMPLETE);

    fs::write(cwd.join("a.txt"), "second\n").unwrap();
    let (second, begin, bodies, end) = revision(&mut client, slot).await;
    let DiffFrame::Begin {
        base_revision,
        entries,
        ..
    } = begin
    else {
        unreachable!()
    };
    assert!(second > first);
    assert_eq!(base_revision, first);
    let sent: Vec<_> = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.body))
        .collect();
    assert_eq!(sent, [("a.txt", true), ("b.txt", false)]);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0].path, "a.txt");
    assert_eq!(bodies[0].hunks[0].lines[1].content, "second");
    assert_eq!(end, COMPLETE);

    client
        .send_session(json!({"type":"diff.unsubscribe.request","subscriptionId":id}))
        .await;
    let response = client
        .request(
            subscribe(json!({"kind":"index"}), worktree.clone()),
            "diff.subscribe.response",
        )
        .await;
    let slot = u8::try_from(response["slot"].as_u64().unwrap()).unwrap();
    let (_, begin, bodies, _) = revision(&mut client, slot).await;
    let DiffFrame::Begin {
        base_revision,
        entries,
        ..
    } = begin
    else {
        unreachable!()
    };
    assert_eq!((base_revision, entries.len()), (0, 1));
    assert_eq!(bodies[0].hunks[0].lines[1].content, "first");

    // An unknown revision fails the revision, not the subscription.
    let response = client
        .request(
            subscribe(json!({"kind":"rev","rev":"missing"}), worktree.clone()),
            "diff.subscribe.response",
        )
        .await;
    let missing = u8::try_from(response["slot"].as_u64().unwrap()).unwrap();
    assert_ne!(missing, slot);
    let (_, _, _, end) = revision(&mut client, missing).await;
    let DiffFrame::End { error, .. } = end else {
        unreachable!()
    };
    let error = error.unwrap();
    assert_eq!(error.code, DiffErrorCode::RefNotFound);
    assert_eq!(error.message, "Revision not found: missing");

    let outside = tempfile::tempdir().unwrap();
    for (message, code) in [
        (subscribe(worktree.clone(), head.clone()), "INVALID_COMPARE"),
        (
            json!({"type":"diff.subscribe.request","cwd":outside.path(),"base":head,"head":worktree}),
            "NOT_GIT_REPO",
        ),
    ] {
        let response = client.request(message, "diff.subscribe.response").await;
        assert_eq!(response["error"]["code"], code);
        assert_eq!(response["subscriptionId"], "");
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn clients_of_one_comparison_each_follow_it() {
    let home = tempfile::tempdir().unwrap();
    let repo = staged_repo();
    let cwd = repo.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let subscribe = json!({
        "type": "diff.subscribe.request",
        "cwd": cwd,
        "base": {"kind": "rev", "rev": "HEAD"},
        "head": {"kind": "worktree"},
    });
    let mut clients = Vec::new();
    for _ in 0..2 {
        let (mut client, _) =
            Client::connect_with_options(&daemon, Some(json!(["workspace.read"])), true).await;
        let response = client
            .request(subscribe.clone(), "diff.subscribe.response")
            .await;
        let slot = u8::try_from(response["slot"].as_u64().unwrap()).unwrap();
        let id = response["subscriptionId"].as_str().unwrap().to_owned();
        // A client that joins later starts with the whole diff too.
        let (_, _, bodies, end) = revision(&mut client, slot).await;
        assert_eq!(bodies.len(), 2);
        assert_eq!(end, COMPLETE);
        clients.push((client, slot, id));
    }
    fs::write(cwd.join("a.txt"), "second\n").unwrap();
    for (client, slot, _) in &mut clients {
        let (_, _, bodies, _) = revision(client, *slot).await;
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].hunks[0].lines[1].content, "second");
    }
    // One leaving does not end it for the other.
    let (mut first, _, id) = clients.remove(0);
    first
        .send_session(json!({"type":"diff.unsubscribe.request","subscriptionId":id}))
        .await;
    drop(first);
    fs::write(cwd.join("a.txt"), "third\n").unwrap();
    let (client, slot, _) = &mut clients[0];
    let (_, _, bodies, _) = revision(client, *slot).await;
    assert_eq!(bodies[0].hunks[0].lines[1].content, "third");
    drop(clients);
    daemon.shutdown().await.unwrap();
}
