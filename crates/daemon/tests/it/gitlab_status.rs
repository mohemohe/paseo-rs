//! Offline GitLab status through the daemon's checkout and workspace APIs.

use crate::workspace_rpc;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    integrations::OfflineCommitMessageGenerator, start_daemon_with_integrations,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command, sync::Arc, time::Duration};
use tempfile::TempDir;

struct Offline;
impl ClaudeUsageBackend for Offline {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }
    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude request")
    }
}

const GLAB: &str = r#"#!/bin/sh
echo "$*" >> "$0.calls"
case "$1 $2" in
 "auth status") exit 0;;
 "api projects/acme%2Fwidgets") echo '{"default_branch":"feature/one","forked_from_project":{"path_with_namespace":"org/core/widgets"}}';;
 "mr list")
   case "STATE" in
     empty) echo "No merge requests match your search" >&2; exit 1;;
     private) echo "404 Project Not Found" >&2; exit 1;;
   esac
   [ "$*" = "mr list --all --source-branch feature/one --order updated_at --sort desc --per-page 100 -F json" ] || exit 1
   echo '[{"iid":99,"state":"opened","source_branch":"other"},{"iid":1,"state":"closed","source_branch":"feature/one"},{"iid":2,"state":"merged","source_branch":"feature/one","sha":"HEAD_SHA"},OPEN_MR]';;
 "mr view")
   if [ "STATE" = vanished ]; then echo "NO OPEN MERGE REQUEST" >&2; exit 1; fi
   [ "$*" = "mr view IID -F json" ] || exit 1
   echo '{"iid":IID,"references":{"full":"org/core/widgets!IID"},"title":"Widgets","state":"STATE","web_url":"https://gitlab.com/org/core/widgets/-/merge_requests/IID","source_branch":"feature/one","target_branch":"main","sha":"HEAD_SHA","detailed_merge_status":"mergeable","blocking_discussions_resolved":false,"head_pipeline":{"id":7,"status":"success"}}';;
 "api projects/org%2Fcore%2Fwidgets/merge_requests/IID/approvals") echo '{"approvals_required":3,"approvals_left":1}';;
 "api projects/org%2Fcore%2Fwidgets/pipelines/7")
   [ "STATE" = opened ] || exit 1
   echo '{"id":7,"status":"failed"}';;
 "api projects/org%2Fcore%2Fwidgets/pipelines/7/jobs?per_page=100&page=1")
   echo '[{"id":4,"status":"manual","name":"deploy"},{"id":3,"status":"failed","allow_failure":true,"name":"lint","stage":"test","web_url":"https://gitlab.com/job"}]';;
 *) exit 1;;
esac
"#;

async fn checkout(host: &str, mode: &str) -> (Value, Value, String) {
    let root = TempDir::new().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "-b", "feature/one"]);
    git(&["commit", "--allow-empty", "-qm", "init"]);
    git(&[
        "remote",
        "add",
        "origin",
        &format!("https://{host}/acme/widgets.git"),
    ]);
    if mode == "merged" {
        git(&["branch", "main"]);
        git(&["branch", "-m", "local-topic"]);
        git(&["config", "branch.local-topic.remote", "origin"]);
        git(&[
            "config",
            "branch.local-topic.merge",
            "refs/heads/feature/one",
        ]);
    }
    let glab = root.path().join("glab");
    if mode != "missing" {
        let script = match mode {
            "logged_out" => "#!/bin/sh\nexit 1".to_owned(),
            "merged" => GLAB.replace(",OPEN_MR", "").replace("IID", "2"),
            _ => GLAB
                .replace(
                    "OPEN_MR",
                    r#"{"iid":3,"state":"opened","source_branch":"feature/one"}"#,
                )
                .replace("IID", "3"),
        }
        .replace("STATE", mode)
        .replace("HEAD_SHA", &git(&["rev-parse", "HEAD"]));
        fs::write(&glab, script).unwrap();
        fs::set_permissions(&glab, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: root.path().join("home"),
            listen: "0".into(),
        },
        DaemonIntegrations {
            plugin_registry: None,
            network_interfaces: std::sync::Arc::new(
                paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
            ),
            tunnels: Vec::new(),
            gh_program: root.path().join("missing-gh"),
            ssh_program: root.path().join("missing-ssh"),
            tea_program: "/nonexistent/paseo-tests/tea".into(),
            glab_program: glab,
            git_poll_interval: Duration::from_secs(60),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            claude_usage: Arc::new(Offline),
        },
    )
    .await
    .unwrap();
    let mut client = workspace_rpc::Client::connect(&daemon, None).await;
    let status = client
        .request(
            json!({"type":"checkout_pr_status_request","cwd":repo}),
            "checkout_pr_status_response",
        )
        .await;
    let created = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":repo}}),
            "workspace.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let list = client
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    daemon.shutdown().await.unwrap();
    (
        status,
        list["entries"][0].clone(),
        fs::read_to_string(root.path().join("glab.calls")).unwrap_or_default(),
    )
}

#[tokio::test]
async fn open_mr_precedes_head_match_and_pipeline_controls_aggregate() {
    let (status, entry, calls) = checkout("gitlab.com", "opened").await;
    assert_eq!(status["forge"], "gitlab", "{status} {calls}");
    assert_eq!(entry["forge"], "gitlab");
    assert_eq!(entry["forgeWeb"]["referenceRepository"], "org/core/widgets");
    let pr = &entry["githubRuntime"]["pullRequest"];
    assert_eq!(pr["number"], 3, "{entry} {calls}");
    assert_eq!(pr["state"], "open");
    assert_eq!(pr["projectPath"], "org/core/widgets");
    assert_eq!(pr["repoOwner"], "org");
    assert_eq!(pr["repoName"], "widgets");
    assert_eq!(pr["mergeable"], "MERGEABLE");
    assert_eq!(pr["forgeSpecific"]["forge"], "gitlab");
    let facts = &status["status"]["forgeSpecific"];
    assert_eq!(facts, &pr["forgeSpecific"]);
    assert_eq!(facts["approvalsRequired"], 3);
    assert_eq!(facts["approvalsGiven"], 2);
    assert_eq!(facts["blockingDiscussionsResolved"], false);
    assert_eq!(facts["pipelineStatus"], "success");
    assert_eq!(facts["pipelineId"], 7);
    assert!(status["status"].get("github").is_none());
    assert_eq!(pr["checksStatus"], "failure");
    assert_eq!(pr["checks"][0]["status"], "success");
    assert_eq!(pr["checks"][0]["traits"], json!(["warning"]));
    assert_eq!(pr["checks"][1]["status"], "pending");
    assert_eq!(
        pr["checks"][1]["traits"],
        json!(["manual", "action_required"])
    );
    assert!(calls.contains("auth status --hostname gitlab.com"));
}

#[tokio::test]
async fn merged_mr_uses_tracked_head_on_self_managed_host() {
    let (_, entry, calls) = checkout("lab.test", "merged").await;
    let pr = &entry["githubRuntime"]["pullRequest"];
    assert!(
        calls.contains("mr list --all --source-branch feature/one "),
        "{calls}"
    );
    assert_eq!(pr["number"], 2, "{entry} {calls}");
    assert_eq!(pr["state"], "merged");
    assert_eq!(pr["isMerged"], true);
    assert!(calls.contains("api projects/org%2Fcore%2Fwidgets/pipelines/7 --hostname lab.test"));
    assert_eq!(pr["checksStatus"], "success");
    assert_eq!(pr["checks"], json!([]));
    assert!(
        calls
            .lines()
            .filter(|line| line.starts_with("api "))
            .all(|line| line.ends_with("--hostname lab.test"))
    );
}

#[tokio::test]
async fn no_merge_request_diagnostic_is_an_empty_status() {
    for mode in ["empty", "vanished"] {
        let (status, entry, calls) = checkout("gitlab.com", mode).await;
        assert!(calls.contains("mr list "), "{calls}");
        assert_eq!(calls.contains("mr view "), mode == "vanished", "{calls}");
        assert_eq!(status["error"], Value::Null, "{status}");
        assert!(status["status"].is_null(), "{status}");
        assert!(entry["githubRuntime"]["pullRequest"].is_null(), "{entry}");
    }
}

#[tokio::test]
async fn project_not_found_remains_a_forge_error() {
    let (status, _, _) = checkout("gitlab.com", "private").await;
    assert_eq!(
        status["error"]["message"], "glab mr list failed",
        "{status}"
    );
}

#[tokio::test]
async fn missing_and_logged_out() {
    for (mode, expected) in [
        ("missing", "cli_missing"),
        ("logged_out", "unauthenticated"),
    ] {
        let (status, entry, _) = checkout("gitlab.com", mode).await;
        assert_eq!(status["authState"], expected);
        assert_eq!(entry["githubRuntime"]["featuresEnabled"], false);
    }
}
