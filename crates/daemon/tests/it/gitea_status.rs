//! Offline Gitea-family status and worktree checkout through the daemon.
use crate::workspace_rpc::{Client, offline};
use paseo_daemon::{DaemonHandle, start_daemon_with_integrations};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const TEA: &str = r#"#!/bin/sh
echo "$*" >> "$0.calls"
[ "$GIT_TERMINAL_PROMPT" = 0 ] || exit 1
case "$*" in
  "login list -o json")
    echo '[{"name":"other","url":"https://other.test"},{"name":"work","url":"https://HOST:443/"}]';;
  "api --login work -i /api/forgejo/v1/version")
    printf 'HTTP/1.1 VERSION_STATUS\r\nContent-Type: application/json\r\n\r\n{}\n';;
  "api --login work -i repos/acme/widgets")
    echo '{"full_name":"acme/widgets","default_branch":"main","parent":{"full_name":"org/widgets"}}';;
  "api --login work -i repos/acme/widgets/pulls?state=open&limit=50&page=1")
    printf 'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n'
    echo '[{"number":7,"html_url":"https://HOST/acme/widgets/pulls/7","title":"Widgets","state":"open","mergeable":true,"labels":[],"head":{"ref":"feature","sha":"HEAD_SHA"},"base":{"ref":"main"}}]';;
  "api --login work -i repos/acme/widgets/commits/HEAD_SHA/status")
    echo '{"state":"success","statuses":[{"id":11,"context":"lint","status":"success"}]}';;
  "api --login work -i repos/acme/widgets/actions/tasks?limit=50&page=1")
    echo '{"total_count":2,"workflow_runs":[{"id":12,"head_sha":"other","name":"other","status":"success"},{"id":13,"head_sha":"HEAD_SHA","name":"build","status":"failure"}]}';;
  "pr 7 -o json")
    echo '{"index":7,"url":"https://HOST/acme/widgets/pulls/7","title":"Widgets","state":"open","base":"main","head":"feature"}';;
  "api repos/acme/widgets/pulls/7")
    echo '{"flow":0,"head":{"ref":"feature","repo":{"id":1}},"base":{"repo":{"id":1}}}';;
  *) exit 1;;
esac
"#;

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

async fn start(root: &Path, host: &str, version: &str, sha: &str) -> (DaemonHandle, Client) {
    let (config, mut integrations) = offline(&root.join("home"));
    integrations.glab_program = root.join("missing-glab");
    integrations.ssh_program = root.join("missing-ssh");
    integrations.tea_program = root.join("tea");
    let script = TEA
        .replace("HOST", host)
        .replace("VERSION_STATUS", version)
        .replace("HEAD_SHA", sha);
    fs::write(&integrations.tea_program, script).unwrap();
    fs::set_permissions(&integrations.tea_program, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let client = Client::connect(&daemon, None).await;
    (daemon, client)
}

async fn status(host: &str, version: &str, brand: &str) -> (Value, String) {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    git(root.path(), &["init", "-b", "feature", "repo"]);
    git(&repo, &["commit", "--allow-empty", "-m", "init"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://{host}/acme/widgets.git"),
        ],
    );
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let (daemon, mut client) = start(root.path(), host, version, &sha).await;
    let checkout = client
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
    let calls = fs::read_to_string(root.path().join("tea.calls")).unwrap();
    let entry = &list["entries"][0];
    assert_eq!(checkout["forge"], brand, "{checkout} {calls}");
    assert_eq!(entry["forge"], brand, "{entry} {calls}");
    assert_eq!(entry["forgeWeb"]["host"], host);
    assert_eq!(entry["forgeWeb"]["referenceRepository"], "org/widgets");
    let pr = &entry["githubRuntime"]["pullRequest"];
    assert_eq!(pr["number"], 7, "{entry} {calls}");
    assert_eq!(pr["state"], "open");
    assert_eq!(pr["headSha"], sha);
    assert_eq!(pr["projectPath"], "acme/widgets");
    assert_eq!(
        pr["forgeSpecific"],
        json!({"forge":"gitea","mergeable":true,"hasMerged":false,"ciStatus":null})
    );
    assert_eq!(checkout["status"]["forgeSpecific"], pr["forgeSpecific"]);
    (pr.clone(), calls)
}

#[tokio::test]
async fn codeberg_workspace_includes_commit_and_actions_checks() {
    let (pr, calls) = status("codeberg.org", "200 OK", "codeberg").await;
    assert!(!calls.contains("/api/forgejo/v1/version"), "{calls}");
    assert_eq!(pr["checksStatus"], "failure", "{pr} {calls}");
    assert_eq!(pr["checks"].as_array().unwrap().len(), 2);
    assert_eq!(pr["checks"][0]["checkRunId"], 11);
    assert_eq!(pr["checks"][0]["status"], "success");
    assert_eq!(pr["checks"][1]["workflowRunId"], 13);
    assert_eq!(pr["checks"][1]["status"], "failure");
}

#[tokio::test]
async fn self_hosted_probe_uses_matching_login_and_http_status() {
    for (version, brand) in [("200 OK", "forgejo"), ("404 Not Found", "gitea")] {
        let (_, calls) = status("forge.test", version, brand).await;
        assert!(
            calls.contains("api --login work -i /api/forgejo/v1/version"),
            "{calls}"
        );
    }
}

#[tokio::test]
async fn same_repo_checkout_falls_back_to_origin_branch() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    git(dir, &["init", "-b", "main", "seed"]);
    let seed = dir.join("seed");
    git(&seed, &["commit", "--allow-empty", "-m", "base"]);
    git(dir, &["clone", "--bare", "seed", "widgets.git"]);
    git(dir, &["clone", "widgets.git", "repo"]);
    // Only the branch exists on origin, and the clone does not have its tip.
    git(&seed, &["commit", "--allow-empty", "-m", "PR head"]);
    git(
        &seed,
        &["push", "../widgets.git", "HEAD:refs/heads/feature"],
    );
    let sha = git(&seed, &["rev-parse", "HEAD"]);
    let repo = dir.join("repo");
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "git@gitea.com:acme/widgets.git",
        ],
    );
    git(&repo, &["config", "ssh.variant", "ssh"]);
    git(
        &repo,
        &[
            "config",
            "core.sshCommand",
            "sh -c 'exec git-upload-pack ../widgets.git'",
        ],
    );
    let (daemon, mut client) = start(dir, "gitea.com", "404 Not Found", &sha).await;
    let reply = client
        .request(
            json!({"type":"workspace.create.request","source":{
                "kind":"worktree","cwd":repo,"action":"checkout",
                "checkoutSource":{"kind":"change_request","forge":"gitea","number":7}
            }}),
            "workspace.create.response",
        )
        .await;
    let calls = fs::read_to_string(dir.join("tea.calls")).unwrap_or_default();
    assert_eq!(reply["error"], Value::Null, "{reply} {calls}");
    let path = Path::new(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(path, &["rev-parse", "HEAD"]), sha);
    assert_eq!(git(path, &["branch", "--show-current"]), "feature");
    assert_eq!(
        git(path, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/feature"
    );
    assert!(calls.contains("pr 7 -o json"), "{calls}");
    assert!(calls.contains("api repos/acme/widgets/pulls/7"), "{calls}");
    daemon.shutdown().await.unwrap();
}
