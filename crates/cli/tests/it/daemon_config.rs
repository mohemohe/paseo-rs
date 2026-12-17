use crate::binary;
use crate::daemon::{shutdown_test_daemon, start_test_daemon};

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn cli_command(home: &Path) -> Command {
    let mut command = Command::new(binary::paseo_rs());
    command
        .env("PASEO_HOME", home)
        .env_remove("PASEO_HOST")
        .arg("--home")
        .arg(home)
        .arg("daemon");
    command
}

fn run_cli(home: &Path, args: &[&str]) -> Output {
    let output = cli_command(home).arg("config").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn structured(home: &Path, args: &[&str]) -> Value {
    let output = run_cli(home, &[args, &["--json"]].concat());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn local_config_lifecycle_without_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert_eq!(
        structured(home, &["get"]),
        json!({"source":"configured","path":null,"set":true,"value":{}})
    );
    assert!(!home.join("config.json").exists());
    let key = "daemon.relay.enabled";
    let saved = json!({"action":"saved", "applied":false, "message":"Saved; not applied to a running daemon",
        "nextCommand":format!("paseo-rs daemon start --home {}", json!(home))});
    assert_eq!(structured(home, &["set", key, "true"]), saved);
    assert_eq!(
        structured(home, &["get", key]),
        json!({"source":"configured","path":key,"set":true,"value":true})
    );
    assert_eq!(run_cli(home, &["get", key]).stdout, b"true\n");
    assert_eq!(structured(home, &["unset", key]), saved);
    assert_eq!(
        structured(home, &["get", key]),
        json!({"source":"configured","path":key,"set":false,"value":null})
    );
    let prompt = "daemon.appendSystemPrompt";
    let human = run_cli(home, &["set", prompt, "true", "--string"]);
    assert!(
        String::from_utf8_lossy(&human.stdout).contains("Saved; not applied to a running daemon")
    );
    assert_eq!(structured(home, &["get", prompt])["value"], "true");
    run_cli(home, &["set", prompt, "plain text"]);
    assert_eq!(structured(home, &["get", prompt])["value"], "plain text");
}

#[test]
fn redacts_nested_keys_arrays_and_direct_reads() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    run_cli(
        home,
        &[
            "set",
            "daemon.mcp",
            r#"{"extra":[{"ACCESS_key":"hidden","myToken":"hidden","public":1}]}"#,
        ],
    );
    run_cli(
        home,
        &[
            "set",
            "features.dictation.stt",
            r#"{"provider":"openai","apiKey":"hidden"}"#,
        ],
    );
    let data = structured(home, &["get"]);
    assert!(!data.to_string().contains("hidden"));
    assert_eq!(
        data["value"]["daemon"]["mcp"]["extra"][0],
        json!({"ACCESS_key":"[redacted]","myToken":"[redacted]","public":1})
    );
    assert_eq!(
        structured(home, &["get", "features.dictation.stt.apiKey"])["value"],
        "[redacted]"
    );
    assert_eq!(
        run_cli(home, &["get", "features.dictation.stt.apiKey"]).stdout,
        b"\"[redacted]\"\n"
    );
}

#[test]
fn invalid_path_reports_error_without_creating_config() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli_command(dir.path())
        .arg("config")
        .args(["set", "daemon..listen", "0", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let data: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(data["error"]["code"], "UNKNOWN_ERROR");
    assert_eq!(
        data["error"]["message"],
        "Invalid configuration path: daemon..listen"
    );
    assert!(!dir.path().join("config.json").exists());
}

#[test]
fn invalid_listen_is_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli_command(dir.path())
        .args([
            "config",
            "set",
            "daemon.listen",
            "127.0.0.1:70000",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let data: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(data["error"]["code"], "UNKNOWN_ERROR");
    assert!(data["error"]["message"].as_str().unwrap().contains("70000"));
    assert!(!dir.path().join("config.json").exists());
}

#[test]
fn explicit_reload_requires_a_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli_command(dir.path())
        .args(["reload", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let data: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(data["error"]["code"], "DAEMON_NOT_RUNNING");
    assert!(!dir.path().join("config.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_save_on_empty_home_applies_usage_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = crate::daemon::start_with(&dir, crate::offline_daemon::integrations()).await;
    assert!(!dir.path().join("config.json").exists());
    let usage = "daemon.usage.enabled";
    assert_eq!(
        structured(dir.path(), &["set", usage, "false"]),
        json!({
            "action":"saved","appliedPaths":[usage],"restartRequiredPaths":[],"overrideControlledPaths":[]
        })
    );
    shutdown_test_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_reload_running_daemon_and_report_invalid_disk_config() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let file = home.join("config.json");
    std::fs::write(
        &file,
        r#"{"version":1,"daemon":{"usage":{"enabled":true}}}"#,
    )
    .unwrap();
    let daemon = start_test_daemon(&dir).await;
    let usage = "daemon.usage.enabled";
    assert_eq!(
        structured(home, &["set", usage, "false"]),
        json!({
            "action":"saved","appliedPaths":[usage],"restartRequiredPaths":[],"overrideControlledPaths":[]
        })
    );
    let human = cli_command(home).arg("reload").output().unwrap();
    assert!(human.status.success(), "{human:?}");
    assert_eq!(human.stdout, b"Configuration reloaded.\n");
    let output = cli_command(home)
        .args(["reload", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(data.get("restartCommand").is_none());
    for field in [
        "appliedPaths",
        "restartRequiredPaths",
        "overrideControlledPaths",
    ] {
        assert_eq!(data[field], json!([]), "{data}");
    }
    assert_eq!(
        structured(home, &["set", "daemon.listen", "127.0.0.1:6790"]),
        json!({
            "action":"saved","appliedPaths":[],"restartRequiredPaths":["daemon.listen"],"overrideControlledPaths":[]
        })
    );
    let check_hint = |mut command: Command, key: &str, hint: &str| {
        command.arg("reload");
        let human = command.output().unwrap();
        assert!(human.status.success(), "{human:?}");
        assert!(
            String::from_utf8_lossy(&human.stdout).contains(hint),
            "{human:?}"
        );
        let output = command.arg("--json").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data[key], hint, "{data}");
        assert_eq!(
            data.get("restartCommand").is_some(),
            key == "restartCommand"
        );
    };
    let quoted = json!(home.to_string_lossy());
    check_hint(
        cli_command(home),
        "restartCommand",
        &format!("paseo-rs daemon restart --home {quoted}"),
    );
    let mut remote = Command::new(binary::paseo_rs());
    remote
        .env("PASEO_HOME", home)
        .env_remove("PASEO_HOST")
        .arg("--host")
        .arg(daemon.local_addr().to_string())
        .arg("daemon");
    check_hint(
        remote,
        "restartCommand",
        &format!(
            "paseo-rs daemon restart --host {}",
            json!(daemon.local_addr().to_string())
        ),
    );

    let pid = home.join("paseo.pid");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&pid).unwrap()).unwrap();
    record["desktopManaged"] = json!(true);
    std::fs::write(pid, record.to_string()).unwrap();
    check_hint(
        cli_command(home),
        "message",
        "Quit and reopen the Paseo.rs app to restart the daemon.",
    );

    std::fs::write(file, "{").unwrap();
    let failed = cli_command(home)
        .args(["reload", "--json"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let data: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert_eq!(data["error"]["code"], "handler_error", "{data}");
    assert!(
        data["error"]["message"]
            .as_str()
            .unwrap()
            .contains("config.json"),
        "{data}"
    );
    shutdown_test_daemon(daemon).await;
}

#[test]
fn legacy_hosts_are_read_set_and_unset_by_canonical_name() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let file = home.join("config.json");
    let original = r#"{"daemon":{"allowedHosts":["a"]}}"#;
    let saved = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let key = "daemon.hostnames";

    std::fs::write(&file, original).unwrap();
    assert_eq!(structured(home, &["get", key])["value"], json!(["a"]));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    run_cli(home, &["unset", key]);
    assert_eq!(saved(), json!({"daemon":{}}));

    std::fs::write(&file, original).unwrap();
    run_cli(home, &["set", key, r#"["b"]"#]);
    assert_eq!(saved(), json!({"daemon":{"hostnames":["b"]}}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_hint_keeps_ssl_and_redacts_other_values() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&dir).await;
    structured(dir.path(), &["set", "daemon.listen", "127.0.0.1:6790"]);
    let address = daemon.local_addr();
    let output = Command::new(binary::paseo_rs())
        .env("PASEO_HOME", dir.path())
        .env_remove("PASEO_HOST")
        .arg("--host")
        .arg(format!("tcp://{address}?ssl=false&token=secret"))
        .args(["daemon", "reload", "--json"])
        .output()
        .unwrap();
    shutdown_test_daemon(daemon).await;
    assert!(output.status.success(), "{output:?}");
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        data["restartCommand"],
        format!(r#"paseo-rs daemon restart --host "tcp://{address}?ssl=false&token=REDACTED""#)
    );
}
