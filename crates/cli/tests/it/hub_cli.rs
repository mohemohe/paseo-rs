//! `paseo-rs hub` against a Hub on this computer.
use std::{path::Path, process::Stdio, time::Duration};

use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

use crate::fake_hub::{API_KEY, FakeHub, TOKEN};
use crate::{binary, offline_daemon};

/// `(stdout, stderr)`. Neither is a terminal, so no browser opens and nothing is asked.
async fn hub(home: &Path, args: &[&str], exit: i32) -> (String, String) {
    let command = Command::new(binary::paseo_rs())
        .arg("--home")
        .arg(home)
        .arg("hub")
        .args(args)
        .current_dir(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_HUB_URL")
        .env_remove("PASEO_HUB_API_KEY")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(30), command)
        .await
        .unwrap_or_else(|_| panic!("timeout: {args:?}"))
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(output.stdout), text(output.stderr))
}

async fn data(home: &Path, args: &[&str], exit: i32) -> Value {
    let args: Vec<_> = args.iter().copied().chain(["--json"]).collect();
    let (stdout, stderr) = hub(home, &args, exit).await;
    let printed = if stdout.is_empty() { &stderr } else { &stdout };
    serde_json::from_str(printed).unwrap_or_else(|_| panic!("{args:?}: {printed}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_connects_the_daemon_until_logging_out() {
    let mut fake = FakeHub::start().await;
    let origin = &fake.origin();
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let config = DaemonConfig {
        paseo_home: home.to_owned(),
        listen: "0".into(),
    };
    let daemon = start_daemon_with_integrations(config, offline_daemon::integrations_for(home))
        .await
        .unwrap();

    let none = json!({"origin": null, "status": "not_logged_in", "daemonDisconnected": false});
    assert_eq!(data(home, &["logout"], 0).await, none);
    let refused = data(home, &["connect", origin], 1).await;
    assert_eq!(refused["error"]["code"], "HUB_API_KEY_REQUIRED");
    let refused = data(home, &["login", "http://hub.example.org"], 1).await;
    assert_eq!(refused["error"]["code"], "HUB_INVALID_ORIGIN");
    let status = data(home, &["status"], 0).await;
    assert_eq!(status[0]["state"], "not_connected");
    let refused = data(home, &["permissions", "list"], 1).await;
    let message = "This daemon is not connected to a Hub";
    assert_eq!(refused["error"]["message"], message);

    fake.answers().polls = vec![
        json!({"status": "slow_down", "interval": 1}),
        json!({"status": "authorized", "interval": 1, "credential": API_KEY,
            "organizationId": "org"}),
    ];
    let (shown, progress) = hub(home, &["login", origin], 0).await;
    assert!(shown.contains("logged_in"), "{shown}");
    let page = format!("Open {origin}/activate?code=ABCD-1234 to approve CLI login");
    assert!(progress.contains(&page), "{progress}");
    assert!(progress.ends_with("Logged in\n"), "{progress}");
    assert!(!(shown + &progress).contains(API_KEY));
    for path in ["", "/poll", "/poll"] {
        let request = fake.request().await;
        assert_eq!(
            request["path"],
            format!("/api/v1/cli-authorizations{path}"),
            "{request}"
        );
    }

    // The Hub is the one of the login.
    let row = data(home, &["connect", "--permission", "hub.execute"], 0).await;
    assert_eq!(row[0]["hub"], *origin);
    assert_eq!(row[0]["permissions"], "hub.execute");
    let request = fake.request().await;
    assert_eq!(request["path"], "/api/v1/daemons/enrollment-tokens");
    assert_eq!(request["authorization"], format!("Bearer {API_KEY}"));
    let request = fake.request().await;
    assert_eq!(request["path"], "/api/daemons/enroll");
    assert_eq!(request["authorization"], format!("Bearer {TOKEN}"));
    let _socket = fake.socket().await;
    for _ in 0..200 {
        if data(home, &["status"], 0).await[0]["state"] == "connected" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (shown, progress) = hub(home, &["permissions", "grant", "workspace.read"], 0).await;
    assert_eq!(progress, format!("Granted workspace.read to {origin}\n"));
    assert!(shown.contains("hub.execute, workspace.read"), "{shown}");
    let (shown, _) = hub(home, &["permissions", "list"], 0).await;
    assert!(shown.contains("Run agents for Hub automations"), "{shown}");
    let (_, unknown) = hub(home, &["permissions", "grant", "everything"], 1).await;
    assert!(unknown.contains("expected one of daemon.read"), "{unknown}");

    let gone = data(home, &["logout", "--disconnect-daemon"], 0).await;
    let expected = json!({"origin": origin, "status": "logged_out", "daemonDisconnected": true});
    assert_eq!(gone, expected);
    let status = data(home, &["status"], 0).await;
    assert_eq!(status[0]["state"], "not_connected");
    let gone = data(home, &["disconnect"], 0).await;
    assert_eq!(gone[0]["hub"], Value::Null);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_that_nobody_approves_is_not_kept() {
    let fake = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    for (status, message) in [
        ("denied", "Hub CLI login was denied"),
        ("expired", "Hub CLI login expired"),
        ("disclosed", "Hub CLI login was already completed"),
    ] {
        fake.answers().polls = vec![json!({"status": status, "interval": 1})];
        let (_, error) = hub(home.path(), &["login", &fake.origin()], 1).await;
        assert!(error.contains(message), "{error}");
    }
    assert!(!home.path().join("hub-credentials.json").exists());
}
