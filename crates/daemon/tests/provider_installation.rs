//! Exercise the daemon.read provider RPCs with a temporary launcher and offline release feed.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
const INSPECT: &str = "provider.installation.inspect";
const CHECK: &str = "provider.installation.check_updates";
const DIAGNOSTIC: &str = "provider_diagnostic";

fn write_launcher(path: &Path) {
    fs::write(
        path,
        r#"#!/bin/sh
[ "$1" = "--wrapper" ] || exit 1
shift
case "$*" in
    --version)
        if [ -f "$CLAUDE_CONFIG_DIR/stderr" ]; then
            cat "$CLAUDE_CONFIG_DIR/version" >&2
        else
            cat "$CLAUDE_CONFIG_DIR/version"
        fi ;;
    "auth status") echo "Signed in for testing" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

async fn receive(client: &mut Client) -> Value {
    timeout(Duration::from_secs(15), async {
        loop {
            if let Message::Text(text) = client.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "session" && frame["message"]["type"] != "activity_log" {
                    return frame["message"].clone();
                }
            }
        }
    })
    .await
    .expect("provider response timed out")
}

async fn start(
    home: &Path,
    fetch: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
) -> (DaemonHandle, Client) {
    let config = json!({"agents":{"providers":{"claude":{
        "command": [home.join("claude"), "--wrapper"],
        "env": {"CLAUDE_CONFIG_DIR": home}
    }}}});
    fs::write(home.join("config.json"), config.to_string()).unwrap();
    let handle = DaemonConfig {
        paseo_home: home.to_owned(),
        listen: "0".into(),
    }
    .start_with_release_fetcher(fetch)
    .await
    .unwrap();
    let (mut client, _) = connect_async(format!("ws://{}/ws", handle.local_addr()))
        .await
        .unwrap();
    client
        .send(Message::text(
            json!({
                "type":"hello", "clientId":"installation-test", "clientType":"cli",
                "protocolVersion":1, "sessionPermissions":["daemon.read"]
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let status = receive(&mut client).await;
    assert_eq!(
        status["payload"]["features"]["providerInstallation"], true,
        "{status}"
    );
    (handle, client)
}

async fn rpc(client: &mut Client, operation: &str, provider: &str, refresh: bool) -> Value {
    let separator = if operation == DIAGNOSTIC { "_" } else { "." };
    let mut message = json!({
        "type": format!("{operation}{separator}request"), "provider":provider, "requestId":operation
    });
    if refresh {
        message["refresh"] = json!(true);
    }
    client
        .send(Message::text(
            json!({"type":"session","message":message}).to_string(),
        ))
        .await
        .unwrap();
    let response = receive(client).await;
    assert_eq!(
        response["type"],
        format!("{operation}{separator}response"),
        "{response}"
    );
    let payload = &response["payload"];
    assert_eq!(payload["requestId"], operation);
    assert_eq!(payload["provider"], provider);
    if operation != DIAGNOSTIC {
        assert_eq!(payload.get("error"), Some(&Value::Null), "{payload}");
    }
    payload.clone()
}

#[tokio::test]
async fn diagnostic_inspection_and_cached_channel_checks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    write_launcher(&home.join("claude"));
    fs::write(home.join("version"), "2.0.0 (Claude Code)\n").unwrap();
    fs::write(
        home.join("settings.json"),
        r#"{"autoUpdatesChannel":"stable"}"#,
    )
    .unwrap();
    let calls = AtomicUsize::new(0);
    let (handle, mut client) = start(home, move |url| {
        assert_eq!(
            url,
            "https://downloads.claude.ai/claude-code-releases/stable"
        );
        match calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok("2.10.0\n".into()),
            1 => Ok("2.0.0".into()),
            2 => Ok("malformed".into()),
            _ => Err("offline".into()),
        }
    })
    .await;
    let report = rpc(&mut client, DIAGNOSTIC, "claude", false).await;
    let report = report["diagnostic"].as_str().unwrap();
    for expected in [
        "Claude Code",
        "2.0.0",
        "Signed in for testing",
        "Models:",
        "Status:",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    let inspection = rpc(&mut client, INSPECT, "claude", false).await;
    assert_eq!(
        inspection["installation"],
        json!({
            "installUrl":"https://code.claude.com/docs/en/setup#install-claude-code",
            "updateUrl":"https://code.claude.com/docs/en/setup#update-claude-code",
            "canUpdate":true, "inspection":{"status":"installed","version":"2.0.0"}
        })
    );
    for _ in 0..2 {
        assert_eq!(
            rpc(&mut client, CHECK, "claude", false).await["updateCheck"],
            json!({"status":"available","versions":["2.10.0"]})
        );
    }
    assert_eq!(
        rpc(&mut client, CHECK, "claude", true).await["updateCheck"],
        json!({"status":"current"})
    );
    for _ in 0..2 {
        let result = rpc(&mut client, CHECK, "claude", true).await;
        assert_eq!(result["updateCheck"]["status"], "unknown");
        assert!(result["updateCheck"]["message"].is_string());
    }
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_wrapper_and_unsupported_providers_do_not_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (handle, mut client) = start(home, |_| panic!("unexpected release lookup")).await;
    assert_eq!(
        rpc(&mut client, DIAGNOSTIC, "other", false).await["diagnostic"],
        "other\n  Error: Provider other is not configured"
    );
    for (operation, field) in [(INSPECT, "installation"), (CHECK, "updateCheck")] {
        assert_eq!(
            rpc(&mut client, operation, "other", false).await.get(field),
            Some(&Value::Null)
        );
    }
    assert_eq!(
        rpc(&mut client, INSPECT, "claude", false).await["installation"]["inspection"],
        json!({"status":"not_installed"})
    );
    assert_eq!(
        rpc(&mut client, CHECK, "claude", false).await["updateCheck"],
        json!({"status":"unknown","message":"Not installed"})
    );

    write_launcher(&home.join("claude"));
    // No version file yet, so the launcher exits unsuccessfully.
    let failed = rpc(&mut client, INSPECT, "claude", true).await;
    let failure = &failed["installation"]["inspection"];
    assert_eq!(failure["status"], "error");
    assert!(failure["message"].is_string());
    assert_eq!(
        rpc(&mut client, CHECK, "claude", false).await["updateCheck"],
        *failure
    );

    fs::write(home.join("version"), "Wrapper 1.2.3").unwrap();
    assert_eq!(
        rpc(&mut client, INSPECT, "claude", true).await["installation"]["inspection"],
        json!({"status":"installed"})
    );
    assert_eq!(
        rpc(&mut client, CHECK, "claude", true).await["updateCheck"],
        json!({"status":"unknown","message":"The configured command does not report its version"})
    );
    fs::write(home.join("version"), "3.0.0 (Claude Code)").unwrap();
    assert_eq!(
        rpc(&mut client, INSPECT, "claude", false).await["installation"]["inspection"],
        json!({"status":"installed"})
    );
    assert_eq!(
        rpc(&mut client, INSPECT, "claude", true).await["installation"]["inspection"],
        json!({"status":"installed","version":"3.0.0"})
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolves_cask_symlinks_and_keys_checks_by_installed_version() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cask = home.join("Caskroom/claude-code/2.9.0");
    fs::create_dir_all(&cask).unwrap();
    write_launcher(&cask.join("claude"));
    symlink(cask.join("claude"), home.join("claude")).unwrap();
    fs::write(home.join("stderr"), "").unwrap();
    fs::write(home.join("version"), "2.9.0 (claude code)").unwrap();
    let (handle, mut client) = start(home, |url| {
        assert_eq!(url, "https://formulae.brew.sh/api/cask/claude-code.json");
        Ok(r#"{"version":"2.10.0"}"#.into())
    })
    .await;
    assert_eq!(
        rpc(&mut client, CHECK, "claude", false).await["updateCheck"],
        json!({"status":"available","versions":["2.10.0"]})
    );
    fs::write(home.join("version"), "2.10.0 (Claude Code)").unwrap();
    rpc(&mut client, INSPECT, "claude", true).await;
    assert_eq!(
        rpc(&mut client, CHECK, "claude", false).await["updateCheck"],
        json!({"status":"current"})
    );
    handle.shutdown().await.unwrap();
}
