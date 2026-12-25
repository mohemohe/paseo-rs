use crate::binary;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use paseo_core::pid_lock::get_pid_lock_info;
use paseo_core::process::{process_exists, signal_process};
use serde_json::{Value, json};
use tempfile::TempDir;

/// The daemon's home, and what stands in for the user's, where it looks for agent settings.
struct Home(TempDir, TempDir);

impl Drop for Home {
    fn drop(&mut self) {
        if let Ok(Some(lock)) = get_pid_lock_info(self.0.path())
            && let Ok(pid) = u32::try_from(lock.pid)
            && pid > 1
            && pid != std::process::id()
        {
            let _ = signal_process(pid, true);
        }
    }
}

impl Home {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        // Nothing may leave this machine, even once the relay is on.
        let relay = json!({"enabled":false,"endpoint":"127.0.0.1:1"});
        let config = json!({"version":1,"daemon":{"listen":"127.0.0.1:0","relay":relay},
            "agents":{"providers":{"claude":{"enabled":false,"command":[home.path().join("missing-claude")]}}}});
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        Self(home, tempfile::tempdir().unwrap())
    }

    fn command(&self) -> Command {
        let mut command = Command::new(binary::paseo_rs());
        command
            .env("HOME", self.1.path())
            .env("PASEO_HOME", self.0.path());
        for name in [
            "PASEO_HOST",
            "PASEO_DESKTOP_MANAGED",
            "PORT",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "OPENCODE_CONFIG_DIR",
            "XDG_CONFIG_HOME",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command();
        if self.0.path().join("ps").exists() {
            command.env("PASEO_TEST_PS_COMMAND", self.0.path().join("ps"));
        } else if self.0.path().join("native-only").exists() {
            command.env("PASEO_TEST_PS_COMMAND", "");
        }
        let mut child = command
            .env("PASEO_LISTEN", "127.0.0.1:1")
            .arg("daemon")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() >= Duration::from_secs(25) {
                let _ = child.kill();
                panic!("CLI timed out: {args:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(&[args, &["--json"]].concat());
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn start(&self) -> (u32, String) {
        let data = self.json(&["start", "--timeout", "10"]);
        assert_eq!(data["action"], "started");
        let pid = u32::try_from(data["pid"].as_u64().unwrap()).unwrap();
        let listen = data["listen"].as_str().unwrap();
        assert!(listen.starts_with("127.0.0.1:"));
        assert!(listen.parse::<std::net::SocketAddr>().unwrap().port() > 1);
        (pid, listen.to_owned())
    }
}

#[test]
fn managed_lifecycle_ignores_environment_listen() {
    let home = Home::new();
    let (pid, listen) = home.start();
    let second = home.json(&["start"]);
    assert_eq!(second["action"], "already_running");
    assert_eq!(second["pid"], pid);
    let status = home.json(&["status"]);
    assert_eq!(status["localDaemon"], "running");
    assert_eq!(status["connectedDaemon"], "reachable");
    assert_eq!(status["workerPid"], pid, "{status}");
    assert_eq!(status["listen"], listen);
    assert_eq!(status["configuredListen"], "127.0.0.1:0");
    assert!(status["startedAt"].is_string());
    assert_eq!(home.json(&["stop"])["action"], "stopped");
    assert!(!process_exists(pid));
    assert_eq!(home.json(&["stop"])["action"], "not_running");
    let stopped = home.run(&["status"]);
    assert!(stopped.status.success());
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("localDaemon: stopped"));
}

#[test]
fn pairing_needs_the_relay() {
    for running in [false, true] {
        let home = Home::new();
        if running {
            home.start();
            let relay = &home.json(&["status"])["relay"];
            assert_eq!(relay["enabled"], false);
            assert_eq!(relay["endpoint"], "127.0.0.1:1");
        }
        let output = home.run(&["pair", "--json"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let errors = String::from_utf8(output.stderr).unwrap();
        let error: Value = serde_json::from_str(errors.lines().last().unwrap()).unwrap();
        assert_eq!(error["code"], "RELAY_DISABLED");
        assert_eq!(errors.starts_with("Offline pairing offer."), !running);

        let offer = home.json(&["pair", "--relay"]);
        assert_eq!(offer["relayEnabled"], true);
        let link = offer["url"].as_str().unwrap();
        assert!(link.starts_with("https://app.paseo.sh/#offer="), "{link}");
        let id = fs::read_to_string(home.0.path().join("server-id")).unwrap();
        let uri = offer["connectionUri"].as_str().unwrap();
        assert!(
            uri.starts_with(&format!("relay://127.0.0.1:1/{}?key=", id.trim())),
            "{uri}"
        );
        // It is on now, whoever asks.
        assert_eq!(home.json(&["pair"])["url"], link);
        let output = home.run(&["pair"]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "\nScan to pair:\nQR code not shown because terminal width could not be detected.\n\n\
                 Pairing link:\n{link}\n\nConnection URI:\n{uri}\n\n\
                 Treat this pairing link like a password. Anyone with it can access this daemon.\n"
            )
        );
    }
}

#[test]
fn onboarding_starts_the_daemon_and_keeps_a_running_one() {
    let home = Home::new();
    let onboard = |args: &[&str]| {
        let output = home
            .command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let first = onboard(&[]);
    let status = home.json(&["status"]);
    let listen = status["listen"].as_str().unwrap();
    assert!(
        first.starts_with(&format!(
            "Daemon ready on {listen}\nDaemon is running with relay off.\n"
        )),
        "{first}"
    );
    assert!(first.contains("CLI quick reference:"), "{first}");
    assert!(!first.contains("#offer="), "{first}");

    let again = onboard(&["--relay"]);
    let pid = status["workerPid"].as_u64().unwrap();
    assert!(
        again.starts_with(&format!(
            "Daemon already running (PID {pid}); retaining its supervisor.\nConfiguration reloaded.\n"
        )),
        "{again}"
    );
    assert!(
        again.contains("\nPairing link:\nhttps://app.paseo.sh/#offer="),
        "{again}"
    );

    let without = onboard(&["onboard", "--no-relay", "--no-mcp"]);
    assert!(without.contains("Relay pairing skipped"), "{without}");
    let config = fs::read_to_string(home.0.path().join("config.json")).unwrap();
    let daemon = &serde_json::from_str::<Value>(&config).unwrap()["daemon"];
    assert_eq!(daemon["relay"]["enabled"], false);
    assert_eq!(daemon["mcp"]["enabled"], false);
    assert_eq!(daemon["listen"], "127.0.0.1:0");
}

#[test]
fn invalid_start_timeout() {
    let home = Home::new();
    let result = home.run(&["start", "--timeout", "0", "--json"]);
    assert!(!result.status.success());
    let data: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(data["error"]["code"], "INVALID_TIMEOUT");
}

#[test]
fn remote_shutdown_acknowledged_before_exit() {
    let home = Home::new();
    let (pid, listen) = home.start();
    assert_eq!(
        home.json(&["stop", "--host", &listen])["action"],
        "shutdown_requested"
    );
    let started = Instant::now();
    while process_exists(pid) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "daemon {pid} did not exit"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stop_keep_terminals_requests_shutdown_only_when_capable() {
    for capability in [Some(true), None] {
        let (output, supervisor_alive) = mock_local_stop(capability).await;
        if capability == Some(true) {
            assert!(output.status.success(), "{output:?}");
            let data: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(data["action"], "stopped");
            assert_eq!(data["usedLifecycleRpc"], true);
        } else {
            assert!(!output.status.success(), "{output:?}");
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(
                error["error"]["code"], "TERMINALS_KEEP_UNSUPPORTED",
                "{error}"
            );
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(" (v0.11.0) closes terminals when it stops."),
                "{error}"
            );
            assert!(supervisor_alive, "supervisor must not be signalled");
        }
    }
}

#[cfg(unix)]
async fn mock_local_stop(features: Option<bool>) -> (Output, bool) {
    use futures_util::{SinkExt, StreamExt};
    use paseo_core::pid_lock::acquire_pid_lock;
    use tokio_tungstenite::tungstenite::Message;

    let home = Home::new();
    let path = home.0.path().to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen = listener.local_addr().unwrap().to_string();
    let mut supervisor = Command::new("sleep").arg("60").spawn().unwrap();
    let supervisor_pid = supervisor.id();
    acquire_pid_lock(&path, Some(&listen), Some(u64::from(supervisor_pid))).unwrap();
    let expect_shutdown = features == Some(true);
    let child =
        tokio::task::spawn_blocking(move || home.run(&["stop", "--keep-terminals", "--json"]));
    let serve = tokio::spawn(async move {
        let frame =
            |message: Value| Message::text(json!({"type":"session","message":message}).to_string());
        let read = |msg: Message| serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        assert_eq!(read(ws.next().await.unwrap().unwrap())["type"], "hello");
        let mut server_info = json!({
            "status":"server_info","serverId":"fake","hostname":"fake","version":"0.11.0"
        });
        if let Some(capability) = features {
            server_info["features"] = json!({"terminalsSurviveRestart": capability});
        }
        ws.send(frame(json!({"type":"status","payload":server_info})))
            .await
            .unwrap();
        if expect_shutdown {
            let request = &read(ws.next().await.unwrap().unwrap())["message"];
            assert_eq!(request["type"], "shutdown_server_request");
            assert_eq!(request["keepTerminals"], json!(true), "{request}");
            ws.send(frame(json!({"type":"status","payload":{"status":"shutdown_requested","requestId":request["requestId"],"clientId":"fake"}}))).await.unwrap();
        } else {
            loop {
                match ws.next().await {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(Message::Text(text))) => {
                        panic!("unexpected frame before shutdown: {text}")
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(8), serve)
        .await
        .unwrap()
        .unwrap();
    let supervisor_alive = process_exists(supervisor_pid);
    let _ = supervisor.kill();
    let _ = supervisor.wait();
    let output = child.await.unwrap();
    (output, supervisor_alive)
}

#[test]
fn stop_rejects_force_with_keep_terminals() {
    let home = Home::new();
    let output = home.run(&["stop", "--force", "--keep-terminals", "--json"]);
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "INVALID_OPTIONS");
    assert_eq!(
        error["error"]["message"],
        "--force kills terminals; it cannot be combined with --keep-terminals."
    );
}

async fn mock_stop(features: Option<bool>, keep_terminals: bool) -> (Output, String) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let home = Home::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen = listener.local_addr().unwrap().to_string();
    let endpoint = listen.clone();
    let expect_shutdown = !keep_terminals || features == Some(true);
    let child = tokio::task::spawn_blocking(move || {
        let mut args = vec!["stop", "--host", &endpoint, "--json"];
        if keep_terminals {
            args.push("--keep-terminals");
        }
        home.run(&args)
    });
    let serve = async {
        let frame =
            |message: Value| Message::text(json!({"type":"session","message":message}).to_string());
        let read = |msg: Message| serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        assert_eq!(read(ws.next().await.unwrap().unwrap())["type"], "hello");
        let mut server_info = json!({
            "status":"server_info","serverId":"fake","hostname":"fake","version":"0.11.0"
        });
        if let Some(capability) = features {
            server_info["features"] = json!({"terminalsSurviveRestart": capability});
        }
        ws.send(frame(json!({"type":"status","payload":server_info})))
            .await
            .unwrap();
        if expect_shutdown {
            let request = &read(ws.next().await.unwrap().unwrap())["message"];
            assert_eq!(request["type"], "shutdown_server_request");
            if keep_terminals {
                assert_eq!(request["keepTerminals"], json!(true), "{request}");
            } else {
                assert!(request.get("keepTerminals").is_none(), "{request}");
            }
            ws.send(frame(json!({"type":"status","payload":{"status":"shutdown_requested","requestId":request["requestId"],"clientId":"fake"}}))).await.unwrap();
        } else {
            loop {
                match ws.next().await {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(Message::Text(text))) => {
                        panic!("unexpected frame before shutdown: {text}")
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(8), serve)
        .await
        .unwrap();
    (child.await.unwrap(), listen)
}

#[tokio::test]
async fn stop_sends_keep_terminals_only_when_requested() {
    for keep in [true, false] {
        let (output, _) = mock_stop(Some(true), keep).await;
        assert!(output.status.success(), "{output:?}");
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["action"], "shutdown_requested");
    }
}

#[tokio::test]
async fn stop_rejects_keep_terminals_before_sending_shutdown() {
    for features in [None, Some(false)] {
        let (output, listen) = mock_stop(features, true).await;
        assert!(!output.status.success(), "{output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(
            error["error"]["code"], "TERMINALS_KEEP_UNSUPPORTED",
            "{error}"
        );
        assert_eq!(
            error["error"]["message"],
            format!(
                "The daemon at {listen} (v0.11.0) closes terminals when it stops. Update it first, or run `paseo daemon stop` to stop it and close them."
            )
        );
    }
}

#[test]
fn removed_launch_options_and_stopped_restart() {
    let home = Home::new();
    for command in ["start", "restart"] {
        let output = home.run(&[command, "--port", "1", "--json"]);
        assert_eq!(output.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "REMOVED_LAUNCH_OPTION");
        assert_eq!(
            error["error"]["message"],
            "--port was removed. Use paseo daemon config set daemon.listen <value> --home <path>, then start or restart. Deployment environment overrides belong to paseo daemon run."
        );
    }
    let output = home.run(&["restart", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "DAEMON_NOT_RUNNING");
}

fn foreground(home: &Home) -> std::process::Child {
    let mut child = home
        .command()
        .env("PASEO_LISTEN", "127.0.0.1:0")
        .args(["daemon", "run", "--home"])
        .arg(home.0.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        assert_eq!(child.try_wait().unwrap(), None);
        if get_pid_lock_info(home.0.path())
            .ok()
            .flatten()
            .is_some_and(|lock| lock.listen.is_some())
            && home.json(&["status"])["connectedDaemon"] == "reachable"
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "daemon startup timed out"
        );
        thread::sleep(Duration::from_millis(50));
    }
    child
}

#[test]
fn foreground_restart_preserves_listen_override() {
    let home = Home::new();
    let mut child = foreground(&home);
    let before = home.json(&["status"]);
    let listen = before["listen"].as_str().unwrap();
    let result = home.json(&["restart", "--timeout", "10"]);
    assert_eq!(result["action"], "restarted");
    assert_eq!(result["acknowledged"], true);
    assert_eq!(result["previousWorkerPid"], child.id());
    assert_eq!(result["workerPid"], child.id());
    let after = home.json(&["status"]);
    assert_eq!(after["connectedDaemon"], "reachable");
    assert_eq!(after["listen"], listen);
    assert_ne!(after["startedAt"], before["startedAt"]);
    let output = home.run(&["restart", "--host", listen, "--timeout", "10"]);
    assert!(output.status.success(), "{output:?}");
    let pid = child.id();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("Restarted worker {pid} → {pid} at {listen}. Supervisor launch retained.")
    );
    assert_eq!(home.json(&["status", "--host", listen])["workerPid"], pid);
    let exit = thread::spawn(move || child.wait().unwrap());
    assert_eq!(home.json(&["stop"])["action"], "stopped");
    assert!(exit.join().unwrap().success());
}

#[test]
fn foreground_listen_override_survives_config_edit() {
    let home = Home::new();
    let mut child = foreground(&home);
    let result = home.json(&["config", "set", "daemon.listen", "127.0.0.1:6790"]);
    assert_eq!(result["overrideControlledPaths"], json!(["daemon.listen"]));
    assert_eq!(result["restartRequiredPaths"], json!([]));
    let exit = thread::spawn(move || child.wait().unwrap());
    assert_eq!(home.json(&["stop"])["action"], "stopped");
    assert!(exit.join().unwrap().success());
}

#[test]
fn foreground_restart_applies_saved_listener() {
    let home = Home::new();
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = first.local_addr().unwrap().to_string();
    let b = second.local_addr().unwrap().to_string();
    home.json(&["config", "set", "daemon.listen", &a]);
    drop(first);
    let mut child = home
        .command()
        .env_remove("PASEO_LISTEN")
        .args(["daemon", "run"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        assert_eq!(child.try_wait().unwrap(), None);
        let status = home.json(&["status"]);
        if status["connectedDaemon"] == "reachable" {
            assert_eq!(status["listen"], a);
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(50));
    }
    drop(second);
    let edit = home.json(&["config", "set", "daemon.listen", &b]);
    assert_eq!(edit["restartRequiredPaths"], json!(["daemon.listen"]));
    assert_eq!(
        home.json(&["restart", "--timeout", "10"])["action"],
        "restarted"
    );
    let status = home.json(&["status"]);
    assert_eq!(status["listen"], b);
    assert_eq!(status["connectedDaemon"], "reachable");
    assert_eq!(status["workerPid"], child.id());
    let exit = thread::spawn(move || child.wait().unwrap());
    assert_eq!(home.json(&["stop"])["action"], "stopped");
    assert!(exit.join().unwrap().success());
}

#[derive(Clone, Copy, PartialEq)]
enum RestartScenario {
    Normal,
    ReplaceAt(u32),
    ReusedPid,
    StablePid,
    Endpoint(bool),
}

async fn mock_restart(kill: bool, scenario: RestartScenario) -> Output {
    use futures_util::{SinkExt, StreamExt};
    use paseo_core::pid_lock::{acquire_pid_lock, release_pid_lock};
    use tokio_tungstenite::tungstenite::Message;

    let home = Home::new();
    let path = home.0.path().to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen = listener.local_addr().unwrap().to_string();
    acquire_pid_lock(&path, Some(&listen), None).unwrap();
    let renew = matches!(
        scenario,
        RestartScenario::ReusedPid | RestartScenario::StablePid
    );
    if scenario == RestartScenario::StablePid {
        fs::write(path.join("native-only"), "").unwrap();
    }
    #[cfg(unix)]
    if scenario == RestartScenario::ReusedPid {
        use std::os::unix::fs::PermissionsExt;
        let ps = path.join("ps");
        fs::write(
            &ps,
            r#"#!/bin/sh
if [ -f "$PASEO_HOME/replaced" ]; then echo later; else echo earlier; fi
"#,
        )
        .unwrap();
        fs::set_permissions(ps, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let endpoint = listen.clone();
    let child = tokio::task::spawn_blocking(move || {
        let mut args = vec!["restart", "--json", "--timeout", "5"];
        if matches!(scenario, RestartScenario::Endpoint(_)) {
            args.extend(["--host", &endpoint]);
        }
        if kill {
            args.push("--kill-terminals");
        }
        home.run(&args)
    });
    let serve = async {
        let frame =
            |message: Value| Message::text(json!({"type":"session","message":message}).to_string());
        let read = |msg: Message| serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap();
        for pid in [101, 102] {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(read(ws.next().await.unwrap().unwrap())["type"], "hello");
            ws.send(frame(json!({"type":"status","payload":{"status":"server_info","serverId":"fake","hostname":"fake","version":"0.20.3"}}))).await.unwrap();
            let status = read(ws.next().await.unwrap().unwrap());
            if scenario == RestartScenario::ReplaceAt(pid) || (renew && pid == 102) {
                let original = get_pid_lock_info(&path).unwrap().unwrap();
                if scenario == RestartScenario::ReusedPid {
                    fs::write(path.join("replaced"), "").unwrap();
                }
                release_pid_lock(&path, None, None);
                thread::sleep(Duration::from_millis(10));
                acquire_pid_lock(&path, Some(&listen), None).unwrap();
                assert_ne!(
                    get_pid_lock_info(&path).unwrap().unwrap().started_at,
                    original.started_at
                );
            }
            let mut payload = json!({
                "requestId":status["message"]["requestId"],"serverId":"fake","pid":pid,"nodePath":"node","listen":listen,"providers":[]
            });
            if renew {
                let lock = get_pid_lock_info(&path).unwrap().unwrap();
                payload["pid"] = json!(lock.pid);
                payload["startedAt"] = json!(lock.started_at);
            }
            if pid == 102 && scenario == RestartScenario::Endpoint(true) {
                payload["terminalCleanupUnconfirmed"] = json!([
                    {"pid":43,"role":"shell","reason":"timeout","detail":"waiting"},
                    {"pid":44,"role":"worker","reason":"unknown","detail":"unavailable"}
                ]);
            }
            ws.send(frame(
                json!({"type":"daemon.get_status.response","payload":payload}),
            ))
            .await
            .unwrap();
            if pid == 102 || scenario == RestartScenario::ReplaceAt(pid) {
                return;
            }
            let request = &read(ws.next().await.unwrap().unwrap())["message"];
            assert_eq!(request["type"], "restart_server_request");
            assert_eq!(
                request.get("killTerminals"),
                kill.then_some(&Value::Bool(true))
            );
            ws.send(frame(json!({"type":"status","payload":{"status":"restart_requested","requestId":request["requestId"],"clientId":"fake"}}))).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(8), serve)
        .await
        .unwrap();
    child.await.unwrap()
}

#[tokio::test]
async fn restart_sends_kill_terminals_only_when_requested() {
    for kill in [true, false] {
        let output = mock_restart(kill, RestartScenario::Normal).await;
        assert!(output.status.success(), "{output:?}");
    }
}

#[tokio::test]
async fn restart_rejects_supervisor_replacement_before_send_and_at_completion() {
    for (pid, code) in [(101, "DAEMON_REPLACED"), (102, "RESTART_NOT_CONFIRMED")] {
        let output = mock_restart(false, RestartScenario::ReplaceAt(pid)).await;
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], code, "{error}");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Supervisor exited or was replaced for "),
            "{error}"
        );
    }
}

#[tokio::test]
async fn endpoint_restart_checks_terminal_cleanup() {
    let output = mock_restart(true, RestartScenario::Endpoint(true)).await;
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "TERMINAL_CLEANUP_NOT_CONFIRMED");
    assert!(
        mock_restart(true, RestartScenario::Endpoint(false))
            .await
            .status
            .success()
    );
    assert!(
        mock_restart(false, RestartScenario::Endpoint(true))
            .await
            .status
            .success()
    );
}

#[cfg(all(unix, debug_assertions))]
#[tokio::test]
async fn restart_rejects_reused_supervisor_pid() {
    let output = mock_restart(false, RestartScenario::ReusedPid).await;
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "RESTART_NOT_CONFIRMED", "{error}");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn native_process_start_is_present_and_stable() {
    // Renewing the test process's lock requires two matching, nonempty identities.
    let output = mock_restart(false, RestartScenario::StablePid).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn restart_reports_each_unconfirmed_process() {
    let output = mock_restart(true, RestartScenario::Endpoint(true)).await;
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    let error = &response["error"];
    assert_eq!(error["code"], "TERMINAL_CLEANUP_NOT_CONFIRMED");
    let lines = "  pid 43 (shell): timeout (waiting)\n  pid 44 (worker): unknown (unavailable)";
    assert_eq!(error["details"], lines);
    assert!(error["message"].as_str().unwrap().contains(lines));
}
