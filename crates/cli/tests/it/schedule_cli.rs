use crate::{binary, daemon};
use serde_json::{Value, json};
use std::process::{Command, Output};
use tempfile::TempDir;

fn cli(home: &TempDir, args: &[&str]) -> Output {
    Command::new(binary::paseo_rs())
        .current_dir(home.path())
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_AGENT_ID")
        .env("PASEO_HOME", home.path())
        .arg("--home")
        .arg(home.path())
        .arg("schedule")
        .args(args)
        .output()
        .expect("run schedule")
}
fn success(home: &TempDir, args: &[&str]) -> String {
    let out = cli(home, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn data(home: &TempDir, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    serde_json::from_str(&success(home, &args)).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let daemon = daemon::start_test_daemon(&home).await;
    let created = data(
        &home,
        &[
            "create",
            " check ",
            "--every",
            "1d",
            "--provider",
            "claude/a/b",
            "--name",
            "daily",
            "--thinking",
            "high",
            "--no-archive-on-finish",
            "--max-runs",
            "5",
            "--expires-in",
            "2d3h",
        ],
    );
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["cadence"], "cron:0 0 * * *");
    assert_eq!(created["target"], "new-agent:claude/a/b");
    assert_eq!(created.as_object().unwrap().len(), 7);
    assert_eq!(data(&home, &["ls"]), json!([created]));
    assert_eq!(success(&home, &["ls", "-q"]).trim(), id);
    let table = success(&home, &["ls"]);
    assert_eq!(
        table
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["ID", "NAME", "CADENCE", "TARGET", "STATUS", "NEXT", "RUN"]
    );
    assert!(table.contains("daily"));
    let record = data(&home, &["inspect", id]);
    assert_eq!(record["prompt"], "check");
    assert_eq!(record["target"]["config"]["thinkingOptionId"], "high");
    assert_eq!(record["target"]["config"]["archiveOnFinish"], false);
    assert_eq!(record["maxRuns"], 5);
    assert!(record["expiresAt"].is_string());
    assert!(success(&home, &["inspect", id]).contains("ArchiveOnFinish"));
    assert_eq!(data(&home, &["pause", id])["status"], "paused");
    assert_eq!(data(&home, &["resume", id])["status"], "active");
    let updated = data(
        &home,
        &[
            "update",
            id,
            "--name",
            "",
            "--prompt",
            "new",
            "--no-max-runs",
            "--no-expires-in",
            "--archive-on-finish",
            "--model",
            "other",
            "--every",
            "6h",
        ],
    );
    assert_eq!(updated["prompt"], "new");
    assert_eq!(updated["cadence"]["expression"], "0 */6 * * *");
    for field in ["name", "maxRuns", "expiresAt"] {
        assert_eq!(updated.get(field), Some(&Value::Null))
    }
    assert_eq!(updated["target"]["config"]["model"], "other");
    assert_eq!(updated["target"]["config"]["archiveOnFinish"], true);
    assert_eq!(data(&home, &["inspect", id]), updated);
    assert_eq!(data(&home, &["logs", id]), json!([]));
    assert_eq!(
        data(&home, &["delete", id]),
        json!({"id":id,"status":"deleted"})
    );
    assert_eq!(data(&home, &["ls"]), json!([]));
    daemon::shutdown_test_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_and_existing_agent_visibility() {
    let home = tempfile::tempdir().unwrap();
    let daemon = daemon::start_test_daemon(&home).await;
    let s = data(
        &home,
        &[
            "create",
            "check",
            "--cron",
            "0 9 * * *",
            "--timezone",
            "Asia/Tokyo",
            "--provider",
            "claude",
        ],
    );
    assert_eq!(s["cadence"], "cron:0 9 * * * (Asia/Tokyo)");
    let old = data(
        &home,
        &[
            "create",
            "legacy",
            "--every",
            "1d",
            "--target",
            "abcdef12-3456-4789-abcd-ef1234567890",
        ],
    );
    let id = old["id"].as_str().unwrap();
    assert_eq!(old["target"], "agent:abcdef1");
    assert_eq!(data(&home, &["ls"]), json!([s]));
    assert_eq!(data(&home, &["ls", "--all"]).as_array().unwrap().len(), 2);
    assert_eq!(
        String::from_utf8(cli(&home, &["ls"]).stderr)
            .unwrap()
            .trim(),
        "Schedules targeting existing agents: 1 hidden. Use --all to include them."
    );
    assert!(cli(&home, &["ls", "--json"]).stderr.is_empty());
    for op in ["inspect", "logs", "pause", "resume", "run-once", "update"] {
        let mut args = vec![op, id];
        if op == "update" {
            args.extend(["--name", "changed"])
        }
        let out = cli(&home, &args);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!("Schedule not found: {id}")),
            "{op}: {out:?}"
        );
    }
    assert_eq!(data(&home, &["delete", id])["status"], "deleted");
    daemon::shutdown_test_daemon(daemon).await;
}

#[test]
fn invalid_arguments() {
    let home = tempfile::tempdir().unwrap();
    for (args, code) in [
        (vec!["create", "x"], "INVALID_CADENCE"),
        (
            vec!["create", "x", "--every", "1h", "--cron", "x"],
            "INVALID_CADENCE",
        ),
        (
            vec!["create", "x", "--every", "1h30m"],
            "UNREPRESENTABLE_CADENCE",
        ),
        (
            vec!["create", "x", "--every", "30s"],
            "UNREPRESENTABLE_CADENCE",
        ),
        (
            vec!["create", "x", "--every", "5m", "--timezone", "UTC"],
            "INVALID_TIME_ZONE",
        ),
        (vec!["create", "x", "--every", "5m"], "MISSING_PROVIDER"),
        (
            vec!["create", "x", "--every", "5m", "--target", "self"],
            "INVALID_TARGET",
        ),
        (
            vec![
                "create", "x", "--every", "5m", "--target", "agent", "--mode", "x",
            ],
            "INVALID_TARGET",
        ),
        (vec!["update", "id"], "NO_UPDATES"),
        (vec!["update", "id", "--max-runs", "0"], "INVALID_INTEGER"),
        (vec!["update", "id", "--prompt", " "], "INVALID_PROMPT"),
        (
            vec!["update", "id", "--provider", "claude/x", "--model", "y"],
            "CONFLICTING_MODEL_OPTIONS",
        ),
    ] {
        let mut args = args;
        args.push("--json");
        let out = cli(&home, &args);
        assert!(!out.status.success());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|_| panic!("{out:?}"));
        assert_eq!(err["error"]["code"], code, "{args:?}");
    }
}
