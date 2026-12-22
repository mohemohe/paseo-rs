//! Exercise provider RPCs with a temporary shell launcher and offline release feed.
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
const UPDATE: &str = "provider.installation.update";
const SUBSCRIBE: &str = "provider.installation.update.subscribe";
const PROGRESS: &str = "provider.installation.update.progress";
const CLEARED: &str = "provider.installation.update.cleared";

fn write_launcher(path: &Path) {
    fs::write(
        path,
        r#"#!/bin/sh
[ "$1" = "--wrapper" ] || exit 1
shift
case "$*" in
    --version)
        echo probe >> "$CLAUDE_CONFIG_DIR/probes"
        if [ -f "$CLAUDE_CONFIG_DIR/stderr" ]; then
            cat "$CLAUDE_CONFIG_DIR/version" >&2
        else
            cat "$CLAUDE_CONFIG_DIR/version"
        fi ;;
    "auth status") echo "Signed in for testing" ;;
    update)
        cd "$CLAUDE_CONFIG_DIR" || exit 2
        echo run >> runs
        if [ -f stop ]; then kill -TERM "$$"; fi
        if [ -f flood ]; then
            cat flood
            echo tail
        fi
        printf 'starting\n\343'
        echo warning >&2
        while [ -f hold ]; do sleep 0.02; done
        printf '\201\202\n'
        echo finished > done
        if [ -f fail ]; then exit 3; fi ;;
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
        "env": {"CLAUDE_CONFIG_DIR": home, "PATH": format!("{}:/usr/bin:/bin", home.display())}
    }}}});
    fs::write(home.join("config.json"), config.to_string()).unwrap();
    let handle = DaemonConfig {
        paseo_home: home.to_owned(),
        listen: "0".into(),
    }
    .start_with_release_fetcher(fetch)
    .await
    .unwrap();
    let client = connect(&handle, "installation-test", false, "daemon.read").await;
    (handle, client)
}

async fn connect(handle: &DaemonHandle, id: &str, modern: bool, permission: &str) -> Client {
    let (mut client, _) = connect_async(format!("ws://{}/ws", handle.local_addr()))
        .await
        .unwrap();
    client
        .send(Message::text(
            json!({
                "type":"hello", "clientId":id, "clientType":"cli",
                "protocolVersion":1, "sessionPermissions":[permission],
                "capabilities":{"owned_subscriptions":modern}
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
    client
}

async fn send(client: &mut Client, message: Value) {
    client
        .send(Message::text(
            json!({"type":"session","message":message}).to_string(),
        ))
        .await
        .unwrap();
}

async fn rpc(client: &mut Client, operation: &str, provider: &str, refresh: bool) -> Value {
    let separator = if operation == DIAGNOSTIC { "_" } else { "." };
    let mut message = json!({
        "type": format!("{operation}{separator}request"), "provider":provider, "requestId":operation
    });
    if refresh {
        message["refresh"] = json!(true);
    }
    send(client, message).await;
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
async fn update_is_shared_streams_deltas_and_invalidates_reads_after_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let exe = home.join("claude");
    write_launcher(&exe);
    fs::write(home.join("hold"), "").unwrap();
    fs::write(home.join("version"), "2.0.0 (Claude Code)").unwrap();
    let calls = AtomicUsize::new(0);
    let (handle, mut reader) = start(home, move |_| {
        Ok(if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            "3.0.0"
        } else {
            "2.0.0"
        }
        .to_owned())
    })
    .await;
    assert_eq!(
        rpc(&mut reader, CHECK, "claude", false).await["updateCheck"]["status"],
        "available"
    );
    let mut observer = connect(&handle, "observer", true, "daemon.read").await;
    let sub = rpc(&mut observer, SUBSCRIBE, "claude", false).await;
    assert_eq!(sub.get("update"), Some(&Value::Null));
    assert!(sub["subscriptionId"].is_string());
    let mut manager = connect(&handle, "manager", true, "daemon.manage").await;
    let running = rpc(&mut manager, UPDATE, "claude", false).await["update"].clone();
    let op = &running["operation"];
    assert_eq!(op["status"], "running");
    assert!(uuid::Uuid::parse_str(op["id"].as_str().unwrap()).is_ok());
    assert!(op["startedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(running["output"], json!([]));
    assert_eq!(progress(&mut observer, &sub).await, running);
    let mut output = Vec::new();
    while output.len() < 3 {
        let delta = progress(&mut observer, &sub).await;
        assert_eq!(delta["operation"], *op);
        assert_eq!(delta["output"].as_array().unwrap().len(), 1);
        output.push(delta["output"][0].clone());
    }
    assert_eq!(
        output[0],
        json!({"type":"message","text":format!("Running {} --wrapper update\n", exe.display())})
    );
    assert!(output.contains(&json!({"type":"stdout","text":"starting\n"})));
    assert!(output.contains(&json!({"type":"stderr","text":"warning\n"})));

    manager.close(None).await.unwrap();
    let mut other = connect(&handle, "other", false, "daemon.manage").await;
    let current = json!({"operation":op,"output":output});
    assert_eq!(
        rpc(&mut other, UPDATE, "claude", false).await["update"],
        current
    );
    let mut late = connect(&handle, "late", true, "daemon.read").await;
    let second = rpc(&mut late, SUBSCRIBE, "claude", false).await;
    assert_eq!(second["update"], current);
    assert_ne!(second["subscriptionId"], sub["subscriptionId"]);
    fs::remove_file(home.join("hold")).unwrap();
    let delta = progress(&mut observer, &sub).await;
    assert_eq!(delta["output"], json!([{"type":"stdout","text":"あ\n"}]));
    output.push(delta["output"][0].clone());
    assert_eq!(progress(&mut late, &second).await, delta);
    let settled = progress(&mut observer, &sub).await;
    assert_eq!(progress(&mut late, &second).await, settled);
    assert_eq!(settled["output"], json!([]));
    let done = &settled["operation"];
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["id"], op["id"]);
    assert_eq!(done["startedAt"], op["startedAt"]);
    assert!(done["finishedAt"].is_string());
    assert_eq!(
        done["message"],
        "Claude Code is updated. New agents use the new version; running agents keep theirs until restarted."
    );
    assert_eq!(fs::read_to_string(home.join("runs")).unwrap(), "run\n");
    assert_eq!(
        rpc(&mut reader, CHECK, "claude", false).await["updateCheck"]["status"],
        "current"
    );
    assert_eq!(
        fs::read_to_string(home.join("probes")).unwrap(),
        "probe\nprobe\n"
    );
    let snapshot = rpc(&mut observer, SUBSCRIBE, "claude", false).await;
    assert_eq!(
        snapshot["update"],
        json!({"operation":done,"output":output})
    );
    handle.shutdown().await.unwrap();
}

async fn progress(client: &mut Client, sub: &Value) -> Value {
    let frame = receive(client).await;
    assert_eq!(frame["type"], PROGRESS, "{frame}");
    let payload = &frame["payload"];
    assert_eq!(payload["subscriptionId"], sub["subscriptionId"]);
    assert_eq!(payload["provider"], "claude");
    assert!(payload.get("requestId").is_none());
    json!({"operation":payload["operation"], "output":payload["output"]})
}

#[tokio::test]
async fn failed_updates_clear_only_on_refresh_and_release_stops_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let exe = home.join("claude");
    let (handle, mut reader) = start(home, |_| Ok("2.0.0".into())).await;
    let mut manager = connect(&handle, "manager", true, "daemon.manage").await;
    let mut observer = connect(&handle, "observer", true, "daemon.read").await;
    let sub = rpc(&mut observer, SUBSCRIBE, "claude", false).await;
    for (mode, reason, refresh) in [
        ("missing", "Claude Code is not installed".to_owned(), CHECK),
        (
            "fail",
            format!("{} --wrapper update exited with code 3", exe.display()),
            INSPECT,
        ),
        (
            "stop",
            format!("{} --wrapper update stopped by SIGTERM", exe.display()),
            CHECK,
        ),
    ] {
        if mode == "fail" {
            write_launcher(&exe);
            fs::write(home.join("version"), "2.0.0 (Claude Code)").unwrap();
        }
        fs::write(home.join(mode), "").unwrap();
        let start = rpc(&mut manager, UPDATE, "claude", false).await["update"].clone();
        assert_eq!(start["operation"]["status"], "running");
        assert_eq!(progress(&mut observer, &sub).await, start);
        let failed = loop {
            let delta = progress(&mut observer, &sub).await;
            if delta["operation"]["status"] != "running" {
                break delta;
            }
        };
        assert_eq!(failed["output"], json!([]));
        let op = &failed["operation"];
        assert_eq!(op["id"], start["operation"]["id"]);
        assert_eq!(op["status"], "failed");
        assert_eq!(op["message"], reason);
        rpc(&mut reader, refresh, "claude", false).await;
        let mut late = connect(&handle, mode, true, "daemon.read").await;
        let latest = rpc(&mut late, SUBSCRIBE, "claude", false).await;
        assert_eq!(latest["update"]["operation"], *op);
        send(&mut late, json!({"type":"subscription.release.request","requestId":"release","subscriptionId":latest["subscriptionId"]})).await;
        assert_eq!(
            receive(&mut late).await["type"],
            "subscription.release.response"
        );
        rpc(&mut reader, refresh, "claude", true).await;
        assert_eq!(
            receive(&mut observer).await,
            json!({
                "type":CLEARED, "payload":{"provider":"claude","operationId":op["id"],"subscriptionId":sub["subscriptionId"]}
            })
        );
        assert_eq!(
            rpc(&mut late, SUBSCRIBE, "claude", false)
                .await
                .get("update"),
            Some(&Value::Null)
        );
    }
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn late_snapshot_keeps_bounded_tail_and_shutdown_aborts_the_updater() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    write_launcher(&home.join("claude"));
    fs::write(home.join("hold"), "").unwrap();
    fs::write(home.join("flood"), "🚀".repeat(40_000)).unwrap();
    let (handle, _reader) = start(home, |_| panic!("unexpected release lookup")).await;
    let mut observer = connect(&handle, "observer", true, "daemon.read").await;
    let sub = rpc(&mut observer, SUBSCRIBE, "claude", false).await;
    let mut manager = connect(&handle, "manager", true, "daemon.manage").await;
    rpc(&mut manager, UPDATE, "claude", false).await;
    let mut stdout = String::new();
    while !stdout.ends_with("starting\n") {
        let delta = progress(&mut observer, &sub).await;
        assert_eq!(delta["operation"]["status"], "running");
        for entry in delta["output"].as_array().unwrap() {
            if entry["type"] == "stdout" {
                stdout.push_str(entry["text"].as_str().unwrap());
            }
        }
    }
    assert_eq!(stdout, format!("{}tail\nstarting\n", "🚀".repeat(40_000)));
    let mut late = connect(&handle, "late", true, "daemon.read").await;
    let update = rpc(&mut late, SUBSCRIBE, "claude", false).await["update"].clone();
    assert_eq!(update["truncated"], true);
    let output = update["output"].as_array().unwrap();
    let units: usize = output
        .iter()
        .map(|entry| entry["text"].as_str().unwrap().encode_utf16().count())
        .sum();
    assert!(units <= 65_536);
    let retained: String = output
        .iter()
        .filter(|entry| entry["type"] == "stdout")
        .map(|entry| entry["text"].as_str().unwrap())
        .collect();
    assert!(retained.contains('🚀') && stdout.ends_with(&retained));

    handle.shutdown().await.unwrap();
    fs::remove_file(home.join("hold")).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!home.join("done").exists(), "updater survived shutdown");
}

#[tokio::test]
async fn update_permissions_legacy_and_unsupported_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, mut reader) = start(dir.path(), |_| panic!("unexpected release lookup")).await;
    send(
        &mut reader,
        json!({"type":format!("{SUBSCRIBE}.request"),"requestId":"legacy","provider":"claude"}),
    )
    .await;
    assert_eq!(
        receive(&mut reader).await,
        json!({
            "type":format!("{SUBSCRIBE}.response"),
            "payload":{"provider":"claude","requestId":"legacy","update":null,"error":"Provider update observation requires owned subscriptions"}
        })
    );
    send(
        &mut reader,
        json!({"type":format!("{UPDATE}.request"),"requestId":"denied","provider":"claude"}),
    )
    .await;
    let denied = receive(&mut reader).await;
    assert_eq!(denied["type"], "rpc_error");
    assert_eq!(denied["payload"]["code"], "access_denied");
    let mut manager = connect(&handle, "manager", true, "daemon.manage").await;
    assert_eq!(
        rpc(&mut manager, UPDATE, "other", false)
            .await
            .get("update"),
        Some(&Value::Null)
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn diagnostic_inspection_and_cached_channel_checks() {
    let shell = ["/bin/zsh", "/bin/bash"]
        .into_iter()
        .find(|path| Path::new(path).is_file());
    let selected = shell.unwrap_or("/bin/sh");
    // Set the daemon shell without changing the environment of concurrent tests.
    if !crate::isolated::in_child(
        "provider_installation::diagnostic_inspection_and_cached_channel_checks",
        |command, root| {
            let login = root.join("login");
            fs::create_dir(&login).unwrap();
            write_launcher(&root.join("claude"));
            write_launcher(&login.join("claude"));
            for profile in [".zprofile", ".bash_profile"] {
                fs::write(
                    root.join(profile),
                    "export PATH=\"$HOME/login:/usr/bin:/bin\"\n",
                )
                .unwrap();
            }
            command
                .env("PASEO_TEST_DIAGNOSTIC_CHILD", root)
                .env("HOME", root)
                .env("ZDOTDIR", root)
                .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
                .env("SHELL", selected);
        },
    ) {
        return;
    }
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
    assert!(
        report.contains(&format!(
            "Configured command: {} --wrapper",
            home.join("claude").display()
        )),
        "{report}"
    );
    let root = std::env::var("PASEO_TEST_DIAGNOSTIC_CHILD").unwrap();
    let name = Path::new(selected).file_name().unwrap().to_str().unwrap();
    let mut rows = report.lines();
    assert!(
        rows.any(|row| row == format!("  Daemon shell: {selected}")),
        "{report}"
    );
    assert!(
        rows.any(|row| row.starts_with("  PATH matches:")),
        "{report}"
    );
    let which = rows
        .find_map(|row| row.strip_prefix("  which -a claude: "))
        .expect(report);
    assert_eq!(which, format!("{root}/claude"), "{report}");
    let label = format!("  {name} -lc type -a claude: ");
    let typed = rows.find_map(|row| row.strip_prefix(&label)).expect(report);
    if shell.is_some() {
        assert!(typed.contains(&format!("{root}/login/claude")), "{report}");
    } else {
        eprintln!("No /bin/zsh or /bin/bash available, omitting type -a output assertion");
    }
    assert!(
        rows.any(|row| row.starts_with("  Binary (override):")),
        "{report}"
    );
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
    // An unreadable release is inconclusive, a failed lookup is an error.
    let result = rpc(&mut client, CHECK, "claude", true).await;
    assert_eq!(result["updateCheck"]["status"], "unknown");
    assert!(result["updateCheck"]["message"].is_string());
    assert_eq!(
        rpc(&mut client, CHECK, "claude", true).await["updateCheck"],
        json!({"status":"error","message":"offline"})
    );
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

/// Prints what a provider's CLI prints, and logs each call with its `CODEX_HOME`.
const PROVIDER_CLI: &str = r#"#!/bin/sh
name=$(basename "$0")
echo "$name $* $CODEX_HOME" >> "$CALLS"
case "$name $*" in
    "codex --version") echo "codex-cli 0.178.0" ;;
    "copilot --version") echo "GitHub Copilot CLI 1.0.3." ;;
    "opencode --version") echo "1.2.3" ;;
    "pi --version") printf '\033[1m1.10.0\033[0m\n' ;;
    "omp --version") echo "omp/18.6.1" ;;
    "omp update --check") echo "New version available: 18.7.0" ;;
    "codex update" | "copilot update" | "opencode upgrade" | "pi update --self") echo updated ;;
    "omp update") echo "cannot update" >&2; exit 4 ;;
    *) exit 1 ;;
esac
"#;

#[tokio::test]
async fn every_updatable_provider_reports_checks_and_updates_its_own_cli() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let standalone = home.join("owner/packages/standalone/bin");
    fs::create_dir_all(&standalone).unwrap();
    let calls = home.join("calls");
    let mut providers = serde_json::Map::new();
    for name in ["codex", "copilot", "opencode", "pi", "omp"] {
        let path = if name == "codex" {
            standalone.join(name)
        } else {
            home.join(name)
        };
        fs::write(&path, PROVIDER_CLI).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = vec![json!(path)];
        // The arguments that start an agent are not part of the CLI.
        command.extend(match name {
            "codex" => Some(json!("app-server")),
            "copilot" => Some(json!("--acp")),
            _ => None,
        });
        providers.insert(
            name.into(),
            json!({"command": command, "env": {"CALLS": calls, "CODEX_HOME": "/account"}}),
        );
    }
    providers.insert(
        "missing".into(),
        json!({"extends":"pi","label":"Missing","command":[home.join("none")]}),
    );
    fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":providers}}).to_string(),
    )
    .unwrap();
    let handle = DaemonConfig {
        paseo_home: home.clone(),
        listen: "0".into(),
    }
    .start_with_release_fetcher(|url| match url {
        "https://api.github.com/repos/openai/codex/releases/latest" => {
            Ok(r#"{"tag_name":"rust-v0.179.0"}"#.into())
        }
        "https://pi.dev/api/latest-version" => Ok(r#"{"version":"1.10.0"}"#.into()),
        _ => panic!("unexpected release lookup {url}"),
    })
    .await
    .unwrap();
    let mut manager = connect(&handle, "manager", true, "daemon.manage").await;
    let mut observer = connect(&handle, "observer", true, "daemon.read").await;
    let available = |version: &str| json!({"status":"available","versions":[version]});
    for (provider, version, check, update, result) in [
        (
            "codex",
            "0.178.0",
            available("0.179.0"),
            "update",
            "succeeded",
        ),
        ("copilot", "1.0.3", Value::Null, "update", "succeeded"),
        ("opencode", "1.2.3", Value::Null, "upgrade", "succeeded"),
        (
            "pi",
            "1.10.0",
            json!({"status":"current"}),
            "update --self",
            "succeeded",
        ),
        ("omp", "18.6.1", available("18.7.0"), "update", "failed"),
    ] {
        let installation =
            rpc(&mut observer, INSPECT, provider, false).await["installation"].clone();
        assert_eq!(
            installation["inspection"],
            json!({"status":"installed","version":version}),
            "{provider}"
        );
        assert_eq!(installation["canUpdate"], true);
        assert!(installation["installUrl"].is_string());
        assert_eq!(
            installation.get("updateUrl").is_none(),
            provider == "opencode"
        );
        assert_eq!(
            rpc(&mut observer, CHECK, provider, false).await["updateCheck"],
            check,
            "{provider}"
        );
        rpc(&mut manager, UPDATE, provider, false).await;
        let operation = timeout(Duration::from_secs(10), async {
            loop {
                let mut late = connect(&handle, "late", true, "daemon.read").await;
                let update = rpc(&mut late, SUBSCRIBE, provider, false).await["update"].clone();
                if update["operation"]["status"] != "running" {
                    break update["operation"].clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("update settles");
        assert_eq!(operation["status"], result, "{operation}");
        let calls = fs::read_to_string(&calls).unwrap();
        let codex_home = if provider == "codex" {
            home.join("owner").display().to_string()
        } else {
            "/account".into()
        };
        let line = format!("{provider} {update} {codex_home}");
        assert!(calls.lines().any(|call| call == line), "{line}\n{calls}");
    }
    assert_eq!(
        rpc(&mut observer, INSPECT, "missing", false).await["installation"]["inspection"],
        json!({"status":"not_installed"})
    );
    assert_eq!(
        rpc(&mut observer, CHECK, "missing", false).await["updateCheck"],
        json!({"status":"unknown","message":"Not installed"})
    );
    handle.shutdown().await.unwrap();
}
