use crate::binary;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use paseo_core::pid_lock::get_pid_lock_info;
use paseo_core::process::{process_exists, signal_process};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Home(TempDir);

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
        let config = json!({"version":1,"daemon":{"listen":"127.0.0.1:0"},
            "agents":{"providers":{"claude":{"enabled":false,"command":[home.path().join("missing-claude")]}}}});
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        Self(home)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut child = Command::new(binary::paseo_rs())
            .env("PASEO_HOME", self.0.path())
            .env_remove("PASEO_HOST")
            .env_remove("PASEO_DESKTOP_MANAGED")
            .env("PASEO_LISTEN", "127.0.0.1:1")
            .env_remove("PORT")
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
    let mut child = Command::new(binary::paseo_rs())
        .env("PASEO_HOME", home.0.path())
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_DESKTOP_MANAGED")
        .env("PASEO_LISTEN", "127.0.0.1:0")
        .env_remove("PORT")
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
    let mut child = Command::new(binary::paseo_rs())
        .env("PASEO_HOME", home.0.path())
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_DESKTOP_MANAGED")
        .env_remove("PASEO_LISTEN")
        .env_remove("PORT")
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
