//! Check details through real session messages and offline forge CLIs.
use crate::workspace_rpc::{Client, offline};
use paseo_daemon::start_daemon_with_integrations;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

const GH: &str = r#"#!/bin/sh
case "$*" in
 "api repos/acme/widgets/check-runs/7")
   echo '{"id":7,"name":"CI","status":"completed","conclusion":"failure","html_url":"https://example.org/run","details_url":"https://example.org/details","output":{"summary":"Build failed"},"check_suite":{"workflow_run":{"id":9}}}';;
 "api repos/acme/widgets/check-runs/7/annotations?per_page=20")
   echo '[{"path":"lib.rs","start_line":4,"annotation_level":"failure","message":"bad type"}]';;
 "api repos/acme/widgets/actions/runs/9/jobs?per_page=100")
   echo '{"jobs":[{"id":10,"name":"lint","status":"completed","conclusion":"success"},{"id":11,"name":"build","status":"completed","conclusion":"failure","html_url":"https://example.org/job"}]}';;
 "api repos/acme/widgets/actions/jobs/11/logs")
   awk 'BEGIN {for (i=1; i<=200; i++) print i; printf "build failed"}';;
 *) exit 1;;
esac
"#;

const GLAB: &str = r#"#!/bin/sh
case "$*" in
 "mr view 3 -F json")
   echo '{"iid":3,"web_url":"https://example.org/mr","title":"Widgets","state":"opened","source_branch":"topic","target_branch":"main","target_project_id":22,"head_pipeline":{"id":8,"project_id":42,"status":"running"}}';;
 "api projects/42/pipelines/8")
   echo '{"id":8,"status":"running","ref":"main","sha":"abc","web_url":"https://example.org/ci"}';;
 "api projects/42/pipelines/8/jobs?per_page=100&page=1")
   echo '[{"id":4,"name":"test","stage":"test","status":"running"},{"id":3,"name":"lint","stage":"build","status":"failed","allow_failure":true},{"id":2,"name":"compile","stage":"build","status":"passed","duration":2.5}]';;
 "api projects/:fullpath/pipelines/9") echo '{"id":9,"status":"passed"}';;
 "api projects/:fullpath/pipelines/9/jobs?per_page=100&page=1") echo '[]';;
 *) exit 1;;
esac
"#;

async fn request(host: &str, namespace: &str, mut message: Value) -> Value {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let origin = format!("https://{host}/acme/widgets.git");
    for args in [
        &["init", "-q", "-b", "main"],
        &["remote", "add", "origin", origin.as_str()],
    ] {
        let output = Command::new("git")
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let (config, mut integrations) = offline(&root.path().join("home"));
    integrations.gh_program = root.path().join("gh");
    integrations.glab_program = root.path().join("glab");
    for (path, script) in [
        (&integrations.gh_program, GH),
        (&integrations.glab_program, GLAB),
    ] {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    let rpc = format!("checkout.{namespace}.get_check_details");
    message["type"] = json!(format!("{rpc}.request"));
    message["cwd"] = json!(repo);
    let payload = client.request(message, &format!("{rpc}.response")).await;
    daemon.shutdown().await.unwrap();
    assert_eq!(payload["cwd"], json!(repo));
    payload
}

#[tokio::test]
async fn github_failed_job_and_log_tail() {
    let payload = request(
        "github.com",
        "forge",
        json!({
            "repoOwner":"acme","repoName":"widgets","checkRunId":7
        }),
    )
    .await;
    assert_eq!(payload["success"], true, "{payload}");
    assert_eq!(payload.get("error"), Some(&Value::Null));
    let details = &payload["details"];
    assert_eq!(details["workflowRunId"], 9);
    assert_eq!(details["detailsUrl"], "https://example.org/details");
    assert_eq!(details["output"]["summary"], "Build failed");
    assert_eq!(
        details["annotations"],
        json!([{
            "path":"lib.rs","startLine":4,"annotationLevel":"failure","message":"bad type"
        }])
    );
    assert!(details.get("pipeline").is_none());
    assert_eq!(details["failedJobs"].as_array().unwrap().len(), 1);
    let job = &details["failedJobs"][0];
    assert_eq!(job["jobId"], 11);
    assert_eq!(job["url"], "https://example.org/job");
    let tail = job["logTail"].as_str().unwrap();
    assert_eq!(tail.lines().count(), 200);
    assert!(tail.starts_with("2\n") && tail.ends_with("build failed"));
    assert_eq!(job["logTruncated"], true);
    assert_eq!(details["truncated"], true);
}

#[tokio::test]
async fn gitlab_mr_pipeline_groups_jobs_in_creation_order() {
    let payload = request(
        "gitlab.com",
        "forge",
        json!({
            "checkRunId":7,"changeRequestNumber":3
        }),
    )
    .await;
    assert_eq!(payload["success"], true, "{payload}");
    let details = &payload["details"];
    assert_eq!(details["checkRunId"], 8);
    assert_eq!(details["name"], "Pipeline (main)");
    assert_eq!(details.get("workflowRunId"), Some(&Value::Null));
    assert_eq!(details["failedJobs"], json!([]));
    let pipeline = &details["pipeline"];
    assert_eq!(pipeline["status"], "running");
    let stages = pipeline["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 2);
    assert_eq!(stages[0]["name"], "build");
    assert_eq!(stages[0]["status"], "success");
    let build = &stages[0]["jobs"];
    assert_eq!(build[0]["rawStatus"], "passed");
    assert_eq!(build[0]["status"], "success");
    assert_eq!(build[0]["durationSeconds"], 2.5);
    assert_eq!(build[1]["status"], "failed");
    assert_eq!(build[1]["allowFailure"], true);
    assert_eq!(stages[1]["name"], "test");
    assert_eq!(stages[1]["status"], "running");
}

#[tokio::test]
async fn missing_ids_rejected_even_with_mr_number() {
    let payload = request("gitlab.com", "forge", json!({"changeRequestNumber":3})).await;
    assert_eq!(payload["success"], false);
    assert_eq!(payload.get("details"), Some(&Value::Null));
    assert_eq!(
        payload["error"],
        json!({
            "code":"UNKNOWN",
            "message":"Check details request must address a check by checkRunId or workflowRunId"
        })
    );
}

#[tokio::test]
async fn legacy_github_namespace_preserved_for_gitlab() {
    let payload = request("gitlab.com", "github", json!({"checkRunId":9})).await;
    assert_eq!(payload["success"], true, "{payload}");
    assert_eq!(payload["details"]["pipeline"]["id"], 9);
    assert_eq!(payload["details"]["name"], "Pipeline #9");
}
