use crate::workspace_rpc::{Client, start};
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
