//! Offline GitHub polling through the daemon's workspace and checkout APIs.

use crate::workspace_rpc::Client;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, integrations::OfflineCommitMessageGenerator,
    start_daemon_with_integrations,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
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

// The first alias depends on which checkout finished reading git first.
const GH: &str = r#"#!/bin/sh
dir=$(dirname "$0")
printf '%s %s\n' "$GH_HOST" "$*" >> "$dir/gh.log"
case "$1 $2" in
  "api --hostname") exit 0;;
  "repo view") echo '{"parent":null}';;
  "pr view") cat "$dir/legacy";;
  "api graphql")
    [ "$3" = "-f" ] || exit 1
    case "$4" in
      "query=query PaseoBatchPullRequestStatus "*) kind=status;;
      "query=query PaseoBatchPullRequestChecks "*) kind=checks;;
      *) exit 1;;
    esac
    case "$4" in
      *'t0: repository(owner: "acme", name: "beta")'*) first=beta;;
      *'t0: repository(owner: "upstream", name: "alpha")'*) first=parent;;
      *) first=alpha;;
    esac
    cat "$dir/$kind-$first" || exit 1
    if [ -f "$dir/$kind-error" ]; then echo "gh: partial failure" >&2; exit 1; fi;;
  *) exit 1;;
esac
"#;

fn repo(root: &Path, host: &str, name: &str) -> PathBuf {
    let path = root.join(name);
    fs::create_dir(&path).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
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
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q", "-b", "feature/x"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    git(&[
        "remote",
        "add",
        "origin",
        &format!("https://{host}/acme/{name}.git"),
    ]);
    path.canonicalize().unwrap()
}

fn pr(name: &str, number: u64) -> Value {
    json!({
        "url":format!("https://github.com/acme/{name}/pull/{number}"),
        "number":number,"title":name,"state":"OPEN","headRefName":"feature/x","headRefOid":"abc",
        "baseRefName":"main","headRepositoryOwner":{"login":"ACME"},
        "mergeable":"MERGEABLE","reviewDecision":"REVIEW_REQUIRED"
    })
}

fn status(node: Value) -> Value {
    let mut other = node.clone();
    other["headRepositoryOwner"]["login"] = json!("other-fork");
    other["number"] = json!(999);
    json!({"owner":{"login":"acme"},"defaultBranchRef":{"name":"main"},"isFork":false,
        "parent":null,"pullRequests":{"nodes":[other,node]}})
}

fn checks(state: &str) -> Value {
    json!({"pullRequest":{"commits":{"nodes":[{"commit":{"statusCheckRollup":{
        "state":state, "contexts":{"nodes":[
            {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS",
             "databaseId":7,"checkSuite":{"workflowRun":{"databaseId":8,"workflow":{"name":"CI"}}}},
            {"__typename":"StatusContext","context":"lint","state":state,"targetUrl":"https://example.invalid/1"}
        ]}
    }}}]}}})
}

fn write(root: &Path, file: &str, data: Value) {
    fs::write(root.join(file), data.to_string()).unwrap();
}

fn log(root: &Path) -> String {
    fs::read_to_string(root.join("gh.log")).unwrap()
}

async fn start(root: &Path) -> DaemonHandle {
    let gh = root.join("gh");
    fs::write(&gh, GH).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    write(root, "legacy", pr("legacy", 77));
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":status(pr("alpha", 1))}}),
    );
    write(
        root,
        "checks-alpha",
        json!({"data":{"t0":checks("SUCCESS")}}),
    );
    start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: root.join("home"),
            listen: "0".into(),
        },
        DaemonIntegrations {
            plugin_registry: None,
            network_interfaces: std::sync::Arc::new(
                paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
            ),
            tunnels: Vec::new(),
            gh_program: gh,
            ssh_program: root.join("no-ssh"),
            tea_program: "/nonexistent/paseo-tests/tea".into(),
            glab_program: root.join("no-glab"),
            git_poll_interval: Duration::from_secs(60),
            commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
            claude_usage: Arc::new(Offline),
        },
    )
    .await
    .unwrap()
}

async fn read(client: &mut Client, cwd: &Path) -> Value {
    let response = client
        .request(
            json!({"type":"checkout_pr_status_request","cwd":cwd}),
            "checkout_pr_status_response",
        )
        .await;
    assert!(response["error"].is_null(), "{response}");
    response["status"].clone()
}

async fn refresh(client: &mut Client, cwd: &Path) {
    let result = client
        .request(
            json!({"type":"checkout.refresh.request","cwd":cwd}),
            "checkout.refresh.response",
        )
        .await;
    assert!(result["error"].is_null(), "{result}");
}

async fn pair(root: &Path, partial: bool) -> (Value, Value) {
    let alpha = repo(root, "github.com", "alpha");
    let beta = repo(root, "github.com", "beta");
    let daemon = start(root).await;
    for (first, second, one, two) in [("alpha", "beta", 1, 2), ("beta", "alpha", 2, 1)] {
        let mut response =
            json!({"data":{"t0":status(pr(first, one)), "t1":status(pr(second, two))}});
        if partial {
            response["errors"] = json!([{"message":"not found","path":[if first == "beta" {"t0"} else {"t1"},"pullRequests"]}]);
            write(root, "status-error", Value::Null);
        }
        write(root, &format!("status-{first}"), response);
        write(
            root,
            &format!("checks-{first}"),
            json!({"data":{
                "t0":checks(if first == "alpha" {"PENDING"} else {"FAILURE"}),
                "t1":checks(if second == "alpha" {"PENDING"} else {"FAILURE"})
            }}),
        );
    }
    let mut a = Client::connect(&daemon, None).await;
    let mut b = Client::connect(&daemon, None).await;
    let (one, two) = tokio::join!(read(&mut a, &alpha), read(&mut b, &beta));
    let created = a
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":alpha}}),
            "workspace.create.response",
        )
        .await;
    assert!(created["error"].is_null(), "{created}");
    let listing = a
        .request(
            json!({"type":"fetch_workspaces_request"}),
            "fetch_workspaces_response",
        )
        .await;
    let runtime = &listing["entries"][0]["githubRuntime"];
    assert_eq!(runtime["featuresEnabled"], true);
    assert_eq!(runtime["pullRequest"]["number"], 1, "{runtime}");
    assert_eq!(runtime["pullRequest"]["checks"], one["checks"]);
    daemon.shutdown().await.unwrap();
    (one, two)
}

#[tokio::test]
async fn two_checkouts_share_status_and_checks() {
    let temp = TempDir::new().unwrap();
    let (a, b) = pair(temp.path(), false).await;
    let calls = log(temp.path());
    assert_eq!(
        calls.matches("query PaseoBatchPullRequestStatus").count(),
        1,
        "{calls}"
    );
    assert_eq!(
        calls.matches("query PaseoBatchPullRequestChecks").count(),
        1,
        "{calls}"
    );
    assert_eq!(calls.matches("t1: repository(").count(), 2, "{calls}");
    assert!(calls.contains("headRefName: \"feature/x\", first: 10"));
    assert!(calls.contains("pullRequest(number: 1)") && calls.contains("pullRequest(number: 2)"));
    assert!(!calls.contains("pr view") && !calls.contains("repo view"));
    assert_eq!(a["number"], 1);
    assert_eq!(a["projectPath"], "acme/alpha");
    assert_eq!(a["reviewDecision"], "pending");
    assert_eq!(a["checksStatus"], "pending");
    assert_eq!(a["checks"][0]["workflow"], "CI");
    assert_eq!(a["checks"][0]["workflowRunId"], 8);
    assert_eq!(a["checks"][1]["name"], "lint");
    assert_eq!(b["number"], 2);
    assert_eq!(b["checksStatus"], "failure");
}

#[tokio::test]
async fn partial_error_only_falls_back_for_the_failed_alias() {
    let temp = TempDir::new().unwrap();
    let (a, b) = pair(temp.path(), true).await;
    let calls = log(temp.path());
    assert_eq!(a["number"], 1, "{calls}");
    assert_eq!(b["number"], 77, "{calls}");
    assert_eq!(calls.matches("pr view").count(), 1, "{calls}");
    assert_eq!(
        calls.matches("query PaseoBatchPullRequestStatus").count(),
        1
    );
    assert!(!calls.contains("pullRequest(number: 2)"));
}

#[tokio::test]
async fn quota_retains_last_result_and_only_pauses_one_host() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let alpha = repo(root, "github.com", "alpha");
    let enterprise = repo(root, "ghe.example.com", "enterprise");
    let daemon = start(root).await;
    let mut client = Client::connect(&daemon, None).await;
    let initial = read(&mut client, &alpha).await;
    assert_eq!(initial["number"], 1);
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":status(pr("alpha", 2)),
        "rateLimit":{"limit":5000,"remaining":2000,"resetAt":"2099-12-15T01:00:00Z"}}}),
    );
    refresh(&mut client, &alpha).await;
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":status(pr("enterprise", 3))}}),
    );
    refresh(&mut client, &alpha).await;
    assert_eq!(read(&mut client, &alpha).await, initial);
    assert_eq!(read(&mut client, &enterprise).await["number"], 3);
    daemon.shutdown().await.unwrap();
    let calls = log(root);
    assert_eq!(
        calls.matches("github.com api graphql").count(),
        3,
        "{calls}"
    );
    assert_eq!(
        calls.matches("ghe.example.com api graphql").count(),
        2,
        "{calls}"
    );
    assert_eq!(
        calls.matches("--hostname ghe.example.com").count(),
        3,
        "{calls}"
    );
    assert!(!calls.contains("pr view"));
}

#[tokio::test]
async fn terminal_checks_freeze_only_after_settling_and_only_for_the_same_sha() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let alpha = repo(root, "github.com", "alpha");
    let daemon = start(root).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut node = pr("alpha", 1);
    node["state"] = json!("CLOSED");
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":status(node.clone())}}),
    );
    write(
        root,
        "checks-alpha",
        json!({"data":{"t0":checks("PENDING")}}),
    );
    assert_eq!(read(&mut client, &alpha).await["checksStatus"], "pending");
    write(
        root,
        "checks-alpha",
        json!({"data":{"t0":checks("SUCCESS")}}),
    );
    refresh(&mut client, &alpha).await;
    assert_eq!(read(&mut client, &alpha).await["checksStatus"], "success");
    write(
        root,
        "checks-alpha",
        json!({"data":{"t0":checks("FAILURE")}}),
    );
    refresh(&mut client, &alpha).await;
    assert_eq!(read(&mut client, &alpha).await["checksStatus"], "success");
    node["headRefOid"] = json!("def");
    let mut changed = status(node);
    write(root, "status-alpha", json!({"data":{"t0":changed}}));
    refresh(&mut client, &alpha).await;
    assert_eq!(read(&mut client, &alpha).await["checksStatus"], "failure");
    changed["defaultBranchRef"]["name"] = json!("feature/x");
    write(root, "status-alpha", json!({"data":{"t0":changed}}));
    refresh(&mut client, &alpha).await;
    assert!(read(&mut client, &alpha).await.is_null());
    daemon.shutdown().await.unwrap();
    assert_eq!(
        log(root)
            .matches("query PaseoBatchPullRequestChecks")
            .count(),
        3
    );
}

#[tokio::test]
async fn fork_uses_parent_with_origin_owner_and_default_branch() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let alpha = repo(root, "github.com", "alpha");
    let daemon = start(root).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut fork = status(pr("alpha", 1));
    fork["isFork"] = json!(true);
    fork["parent"] = json!({"owner":{"login":"upstream"},"name":"alpha"});
    write(root, "status-alpha", json!({"data":{"t0":fork}}));
    let mut node = pr("alpha", 4);
    node["state"] = json!("CLOSED");
    node["url"] = json!("https://github.com/upstream/alpha/pull/4");
    let mut parent = status(node);
    parent["owner"]["login"] = json!("upstream");
    parent["defaultBranchRef"]["name"] = json!("feature/x");
    write(
        root,
        "status-parent",
        json!({"data":{"t0":parent,"origin0":{"defaultBranchRef":{"name":"main"}}}}),
    );
    write(
        root,
        "checks-parent",
        json!({"data":{"t0":checks("SUCCESS")}}),
    );
    assert_eq!(read(&mut client, &alpha).await["number"], 4);
    write(
        root,
        "status-parent",
        json!({"data":{"t0":parent,"origin0":{"defaultBranchRef":{"name":"feature/x"}}}}),
    );
    refresh(&mut client, &alpha).await;
    assert!(read(&mut client, &alpha).await.is_null());
    daemon.shutdown().await.unwrap();
    let calls = log(root);
    assert_eq!(calls.matches("origin0: repository(").count(), 2, "{calls}");
    assert_eq!(
        calls.matches("query PaseoBatchPullRequestStatus").count(),
        3
    );
    assert!(!calls.contains("pr view"));
}

#[tokio::test]
async fn full_unmatched_page_and_failed_checks_use_legacy_lookup() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let alpha = repo(root, "github.com", "alpha");
    let daemon = start(root).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut other = pr("alpha", 1);
    other["headRepositoryOwner"]["login"] = json!("other-fork");
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":{"pullRequests":{"nodes":vec![other; 10]}}}}),
    );
    assert_eq!(read(&mut client, &alpha).await["number"], 77);
    write(
        root,
        "status-alpha",
        json!({"data":{"t0":status(pr("alpha", 2))}}),
    );
    write(
        root,
        "checks-alpha",
        json!({"data":{"t0":null},"errors":[{"path":["t0"]}]}),
    );
    write(root, "checks-error", Value::Null);
    refresh(&mut client, &alpha).await;
    assert_eq!(read(&mut client, &alpha).await["number"], 77);
    daemon.shutdown().await.unwrap();
    assert_eq!(log(root).matches("pr view").count(), 2);
}
