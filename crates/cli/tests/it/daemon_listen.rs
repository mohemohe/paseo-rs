//! `paseo-rs daemon run` listen resolution through the real binary.
//!
//! Environment overrides are set on the spawned child only; the test process
//! environment is never mutated. Every case resolves to a listen value that is
//! rejected before the pid lock or any socket is touched, so no port is bound.

use crate::binary;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const CONFIG_WITH_PIPE_LISTEN: &str = r#"{"version":1,"daemon":{"listen":"pipe://from-config"}}"#;

fn home_with_config(config: &str) -> TempDir {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    fs::write(home.path().join("config.json"), config).expect("write config.json");
    home
}

fn daemon_run(home: &Path, extra_args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(binary::paseo_rs());
    command
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_LISTEN")
        .env_remove("PORT")
        .arg("--home")
        .arg(home)
        .args(["--json", "daemon", "run"])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn paseo-rs daemon run");
    let started = Instant::now();
    loop {
        if child.try_wait().expect("poll daemon run").is_some() {
            return child.wait_with_output().expect("collect daemon run output");
        }
        if started.elapsed() >= COMMAND_TIMEOUT {
            let _ = child.kill();
            let output = child.wait_with_output().expect("collect killed output");
            panic!(
                "daemon run did not reject the listen target; it kept running\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn json_error(output: &Output) -> (String, String) {
    assert!(
        !output.status.success(),
        "daemon run must fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let value: Value = serde_json::from_str(stderr.trim()).expect("JSON error on stderr");
    let code = value["error"]["code"]
        .as_str()
        .expect("error code")
        .to_owned();
    let message = value["error"]["message"]
        .as_str()
        .expect("error message")
        .to_owned();
    (code, message)
}

fn assert_no_pid_lock(home: &TempDir) {
    assert!(
        !home.path().join("paseo.pid").exists(),
        "listen rejection must happen before the pid lock is acquired"
    );
}

#[cfg(not(windows))]
#[test]
fn paseo_listen_env_overrides_config_listen() {
    let home = home_with_config(CONFIG_WITH_PIPE_LISTEN);
    let output = daemon_run(
        home.path(),
        &[],
        &[("PASEO_LISTEN", "pipe://from-env"), ("PORT", "7002")],
    );
    let (code, message) = json_error(&output);
    assert_eq!(code, "LISTEN_UNSUPPORTED", "message: {message}");
    assert!(message.contains("`pipe://from-env`"), "{message}");
    assert!(
        message.contains("Windows named pipe listen targets"),
        "{message}"
    );
    assert_no_pid_lock(&home);
}

#[test]
fn removed_listen_flag_is_rejected() {
    let home = home_with_config(CONFIG_WITH_PIPE_LISTEN);
    let output = daemon_run(
        home.path(),
        &["--listen", "127.0.0.1:1"],
        &[("PASEO_LISTEN", "pipe://from-env")],
    );
    let (code, message) = json_error(&output);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(code, "REMOVED_LAUNCH_OPTION");
    assert_eq!(
        message,
        "--listen was removed. Use paseo daemon config set daemon.listen <value> --home <path>, then start or restart. Deployment environment overrides belong to paseo daemon run."
    );
    assert_no_pid_lock(&home);
}

#[test]
fn invalid_extra_listen_addresses_are_rejected_distinctly() {
    let home = home_with_config(CONFIG_WITH_PIPE_LISTEN);
    let output = daemon_run(
        home.path(),
        &[],
        &[("PASEO_LISTEN", "127.0.0.1:0,127.0.0.1:0")],
    );
    let (code, message) = json_error(&output);
    assert_eq!(code, "LISTEN_INVALID", "message: {message}");
    assert!(
        message.contains("Invalid extra TCP listen address"),
        "{message}"
    );
    assert_no_pid_lock(&home);
}

#[cfg(not(windows))]
#[test]
fn config_listen_is_used_without_overrides() {
    let home = home_with_config(CONFIG_WITH_PIPE_LISTEN);
    let output = daemon_run(home.path(), &[], &[("PORT", "7002")]);
    let (code, message) = json_error(&output);
    assert_eq!(code, "LISTEN_UNSUPPORTED", "message: {message}");
    assert!(message.contains("`pipe://from-config`"), "{message}");
    assert!(message.contains("Windows named pipe"), "{message}");
    assert_no_pid_lock(&home);
}
