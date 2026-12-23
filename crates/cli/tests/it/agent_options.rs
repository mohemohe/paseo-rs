use crate::{binary, fake_claude};
use std::{
    fs,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

async fn setup(name: &str) -> Option<(TempDir, DaemonHandle)> {
    let fake = fake_claude::find()
        .map_err(|e| eprintln!("skipping {name}: {e}"))
        .ok()?;
    let home = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake], "env":{"PASEO_FAKE_CLAUDE_RECORD_DIR":home.path().join("records")}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = timeout(
        Duration::from_secs(8),
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    Some((home, daemon))
}

// Let background turns finish persisting metrics before the temporary home is dropped.
async fn wait_for_turn(home: &Path, run: &Value) {
    let id = run["agentId"].as_str().unwrap();
    success(home, &["agent", "wait", id, "--timeout", "10s"]).await;
}

async fn shutdown(daemon: DaemonHandle) {
    timeout(Duration::from_secs(8), daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}

async fn cli(home: &Path, args: &[&str], exit: i32) -> Output {
    let output = timeout(
        Duration::from_secs(20),
        Command::new(binary::paseo_rs())
            .arg("--home")
            .arg(home)
            .args(args)
            .arg("--json")
            .current_dir(home)
            .env_remove("PASEO_HOME")
            .env_remove("PASEO_HOST")
            .env_remove("PASEO_AGENT_ID")
            .env_remove("PASEO_WORKSPACE_ID")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| panic!("timeout: {args:?}"))
    .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    output
}

#[tokio::test]
async fn wait_preserves_target_errors() {
    let home = tempfile::tempdir().unwrap();
    failure(
        home.path(),
        &["agent", "wait", "id", "--host", "localhost:1234"],
        "TARGET_AMBIGUOUS",
    )
    .await;
    failure(home.path(), &["agent", "wait", "id"], "DAEMON_NOT_RUNNING").await;
}

async fn success(home: &Path, args: &[&str]) -> (Value, String) {
    let output = cli(home, args, 0).await;
    (
        serde_json::from_slice(&output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

async fn failure(home: &Path, args: &[&str], code: &str) -> Value {
    let output = cli(home, args, 1).await;
    let result: Value =
        serde_json::from_slice(&output.stderr).unwrap_or_else(|_| panic!("{output:?}"));
    assert_eq!(result["error"]["code"], code, "{args:?}: {result}");
    result
}

#[tokio::test]
async fn invalid_options() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    for (options, code) in [
        (&["--env", "BAD"][..], "INVALID_ENV"),
        (&["--label", "BAD"], "INVALID_LABEL"),
        (&["--thinking", " "], "INVALID_THINKING_OPTION"),
        (
            &["--provider", "claude/x", "--model", "y"],
            "CONFLICTING_MODEL_OPTIONS",
        ),
        (
            &["--workspace", "W", "--new-workspace", "local"],
            "INVALID_OPTIONS",
        ),
        (&["--wait-timeout", "1.5m"], "INVALID_TIMEOUT"),
    ] {
        let mut args = vec!["agent", "run", "hi"];
        args.extend_from_slice(options);
        failure(h, &args, code).await;
    }
    fs::write(h.join("bad.txt"), "text").unwrap();
    let error = failure(
        h,
        &["agent", "run", "hi", "--image", "bad.txt"],
        "AGENT_CREATE_FAILED",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("File is not an image")
    );
    failure(
        h,
        &["agent", "send", "id", "one", "--prompt", "two"],
        "CONFLICTING_PROMPT_INPUT",
    )
    .await;
    failure(h, &["agent", "send", "id"], "MISSING_PROMPT").await;
    let out = cli(h, &["agent", "send", "id", "hi", "--behavior", "bogus"], 1).await;
    assert!(String::from_utf8_lossy(&out.stderr).contains("--behavior"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_options() {
    let Some((home, daemon)) = setup("run_options").await else {
        return;
    };
    let h = home.path();
    let (run, _) = success(
        h,
        &[
            "agent",
            "run",
            "hello",
            "--label",
            "team=infra",
            "--label",
            "a=b=c",
            "--model",
            "claude-sonnet-4-5",
            "--thinking",
            "high",
            "--env",
            "FOO=bar",
            "--env",
            "PASEO_FAKE_CLAUDE_MARKER=bar",
            "--no-wait",
        ],
    )
    .await;
    let (rows, _) = success(h, &["agent", "ls"]).await;
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == run["agentId"])
        .unwrap();
    assert_eq!(row["labels"], json!({"team":"infra","a":"b=c"}));
    assert_eq!(row["provider"], "claude/claude-sonnet-4-5");
    assert_eq!(row["thinking"], "high");
    timeout(Duration::from_secs(8), async {
        loop {
            if let Ok(bytes) = fs::read(h.join("records/env.json"))
                && let Ok(env) = serde_json::from_slice::<Value>(&bytes)
            {
                assert_eq!(env["PASEO_FAKE_CLAUDE_MARKER"], "bar");
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    wait_for_turn(h, &run).await;
    shutdown(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_and_aliases() {
    let Some((home, daemon)) = setup("workspace_and_aliases").await else {
        return;
    };
    let h = home.path();
    let dir = h.join("project");
    fs::create_dir(&dir).unwrap();
    let (workspace, _) = success(
        h,
        &[
            "workspace",
            "create",
            dir.to_str().unwrap(),
            "--isolation",
            "local",
        ],
    )
    .await;
    let id = workspace["workspaceId"].as_str().unwrap();
    let (run, stderr) = success(
        h,
        &[
            "agent",
            "run",
            "hello",
            "--workspace",
            id,
            "-d",
            "--name",
            "foo",
        ],
    )
    .await;
    assert_eq!(
        Path::new(run["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        dir.canonicalize().unwrap()
    );
    assert_eq!(run["title"], "foo");
    assert!(stderr.contains(&format!("Using workspace {id}")));
    assert!(stderr.contains("Warning: --background (-d) is deprecated. Use --no-wait instead."));
    assert!(matches!(
        run["status"].as_str(),
        Some("created" | "running")
    ));
    wait_for_turn(h, &run).await;
    let (run, stderr) = success(h, &["agent", "run", "hello", "--detach"]).await;
    assert!(matches!(
        run["status"].as_str(),
        Some("created" | "running")
    ));
    assert!(!stderr.contains("deprecated"));
    failure(
        h,
        &["agent", "run", "hello", "--workspace", "unknown"],
        "WORKSPACE_NOT_FOUND",
    )
    .await;
    wait_for_turn(h, &run).await;
    shutdown(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_and_send_images() {
    let Some((home, daemon)) = setup("run_and_send_images").await else {
        return;
    };
    let h = home.path();
    fs::write(h.join("pixel.png"), STANDARD.decode(PNG).unwrap()).unwrap();
    let (run, _) = success(
        h,
        &[
            "agent",
            "run",
            "start",
            "--image",
            "pixel.png",
            "--wait-timeout",
            "10s",
        ],
    )
    .await;
    let id = run["agentId"].as_str().unwrap();
    let prefix = &id[..8];
    let (sent, _) = success(h, &["agent", "send", prefix, "--prompt", "hi", "--no-wait"]).await;
    assert_eq!(sent["agentId"], prefix);
    assert_eq!(sent["status"], "sent");
    assert_eq!(sent["message"], "Message sent, not waiting for completion");
    let (queued, _) = success(
        h,
        &[
            "agent",
            "send",
            id,
            "again",
            "--behavior",
            "queue",
            "--image",
            "pixel.png",
            "--no-wait",
        ],
    )
    .await;
    assert_eq!(queued["agentId"], id);
    assert!(matches!(queued["status"].as_str(), Some("sent" | "queued")));
    if queued["status"] == "queued" {
        assert_eq!(queued["activeTurnBehavior"], "queue");
    } else {
        assert!(queued.get("activeTurnBehavior").is_none());
    }
    timeout(Duration::from_secs(8), async {
        loop {
            let log = fs::read_to_string(h.join("records/stdin.jsonl")).unwrap_or_default();
            let images = log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|frame| {
                    frame["type"] == "user"
                        && frame["message"]["content"]
                            .as_array()
                            .is_some_and(|blocks| {
                                blocks.iter().any(|block| {
                                    block["type"] == "image"
                                        && block["source"]["media_type"] == "image/png"
                                        && block["source"]["data"] == PNG
                                })
                            })
                })
                .count();
            if images == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both run and send should deliver the PNG");
    wait_for_turn(h, &run).await;
    shutdown(daemon).await;
}

#[tokio::test]
async fn output_schema_validation() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::write(h.join("array.json"), "[]").unwrap();
    for (source, message) in [
        (" ", "--output-schema cannot be empty"),
        ("{", "Failed to parse output schema JSON"),
        ("array.json", "Output schema must be a JSON object"),
        ("missing", "Failed to read output schema file: missing"),
    ] {
        let error = failure(
            h,
            &["run", "hi", "--output-schema", source],
            "INVALID_OUTPUT_SCHEMA",
        )
        .await;
        assert_eq!(error["error"]["message"], message);
    }
    for flag in ["--no-wait", "--background", "--detach"] {
        let result = cli(h, &["agent", "run", "hi", "--output-schema", "{}", flag], 1).await;
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains("INVALID_OPTIONS"), "{stderr}");
        assert!(stderr.contains("--output-schema cannot be used with --no-wait"));
    }
}

const ANSWER_SCHEMA: &str =
    r#"{"type":"object","required":["answer"],"properties":{"answer":{"type":"string"}}}"#;

#[tokio::test]
async fn output_schema_returns_only_the_answer() {
    let Some((home, daemon)) = setup("output_schema_returns_only_the_answer").await else {
        return;
    };
    let h = home.path();
    fs::write(h.join("schema.json"), ANSWER_SCHEMA).unwrap();
    for (mut args, schema) in [
        (vec!["run"], ANSWER_SCHEMA),
        (vec!["agent", "run"], "schema.json"),
    ] {
        args.extend([
            "answer me",
            "--output-schema",
            schema,
            "--wait-timeout",
            "10s",
            "--env",
            r#"PASEO_FAKE_CLAUDE_REPLY=Here is the result: {"answer":"yes"}"#,
        ]);
        let (value, _) = success(h, &args).await;
        assert_eq!(value, json!({"answer":"yes"}));
    }
    shutdown(daemon).await;
}

#[tokio::test]
async fn output_schema_retries_twice() {
    let Some((home, daemon)) = setup("output_schema_retries_twice").await else {
        return;
    };
    let h = home.path();
    let schema = json!({
        "type": "object", "required": ["answer"],
        "properties": {
            "answer": {"type": "string"},
            "rows": {"type": "array", "items": {"type": "integer"}}
        }
    })
    .to_string();
    let output = cli(
        h,
        &[
            "run",
            "answer me",
            "--output-schema",
            &schema,
            "--wait-timeout",
            "10s",
            "--env",
            r#"PASEO_FAKE_CLAUDE_REPLY={"answer":42,"rows":[false]}"#,
        ],
        1,
    )
    .await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("OUTPUT_SCHEMA_FAILED"), "{stderr}");
    assert!(
        stderr.contains(r#"/answer: 42 is not of type \"string\""#),
        "{stderr}"
    );
    assert!(
        stderr.contains(r#"/rows/0: false is not of type \"integer\""#),
        "{stderr}"
    );
    let log = fs::read_to_string(h.join("records/stdin.jsonl")).unwrap();
    assert_eq!(log.matches("answer me").count(), 3);
    assert_eq!(
        log.matches("Previous response was invalid with validation errors:")
            .count(),
        2
    );
    shutdown(daemon).await;
}
