//! Checkout PR mutations over the websocket, with a local push destination.
#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use crate::workspace_rpc::{Client, offline};
use paseo_daemon::start_daemon_with_integrations;
use serde_json::{Value, json};

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const GH: &str = r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 $2" in
  "api --hostname") exit 0 ;;
  "repo view")
    if test -f "$dir/fork"; then
      echo '{"owner":{"login":"acme"},"name":"widgets","parent":{"owner":{"login":"upstream"},"name":"widgets"}}'
      exit 0
    fi
    echo '{"owner":{"login":"acme"},"name":"widgets","parent":null,"defaultBranchRef":{"name":"main"}}' ;;
  "repo set-default") exit 1 ;;
  "api repos/upstream/widgets/pulls?"*) echo '[{"number":7}]' ;;
  "api -X")
    if test -f "$dir/fail-create"; then
      echo "creation rejected: $*" >&2
      exit 1
    fi
    git --git-dir="$dir/origin.git" show-ref --verify --quiet refs/heads/feature
    printf '%s\n' "$@" >> "$dir/argv"
    echo '{"html_url":"https://github.com/acme/widgets/pull/7","number":7}' ;;
  "pr view")
    if test -f "$dir/fork"; then
      case "$*" in
        *"--repo upstream/widgets"*) echo '{"number":7,"title":"Widgets","url":"https://github.com/upstream/widgets/pull/7","state":"OPEN","headRefName":"feature","baseRefName":"main","headRepositoryOwner":{"login":"acme"}}' ;;
        *) echo 'no pull requests found' >&2; exit 1 ;;
      esac
      exit 0
    fi
    echo '{"number":7,"title":"Add widgets","url":"https://github.com/acme/widgets/pull/7","state":"OPEN","headRefName":"feature","baseRefName":"main"}' ;;
  "api graphql") cat "$dir/facts" ;;
  "pr merge")
    printf '%s\n' "$@" >> "$dir/argv"
    test "$GH_PROMPT_DISABLED" = 1 ;;
  *) exit 1 ;;
esac
"#;

const GLAB: &str = r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 $2" in
  "auth status") exit 0 ;;
  "api projects/acme%2Fwidgets") echo '{"default_branch":"main"}'; exit 0 ;;
  "mr list") echo '[{"iid":42,"state":"opened","source_branch":"feature"}]'; exit 0 ;;
  "mr view")
    echo '{"iid":42,"title":"Widgets","state":"opened","web_url":"https://gitlab.com/acme/widgets/-/merge_requests/42","source_branch":"feature","target_branch":"main","detailed_merge_status":"mergeable"}'
    exit 0 ;;
  "mr merge") printf '%s\n' "$@" >> "$dir/argv"; exit 0 ;;
  "mr create") ;;
  *) exit 1 ;;
esac
git --git-dir="$dir/origin.git" show-ref --verify --quiet refs/heads/feature
printf '%s\n' "$@" >> "$dir/argv"
echo 'Creating merge request for feature into main'
echo 'https://gitlab.com/acme/widgets/-/merge_requests/42'
"#;

const TEA: &str = r#"#!/bin/sh
case "$*" in
 "login list -o json") echo '[{"name":"gitea.com"}]';;
 "pr create "*)
   printf '%s\n' "$@" > ../argv
   echo 'Created https://gitea.com/acme/widgets/pulls/42.';;
 "api --login gitea.com -i repos/acme/widgets")
   printf 'HTTP/1.1 200 OK\n\n{"default_branch":"main"}\n';;
 "api --login gitea.com -i repos/acme/widgets/pulls?state=open&limit=50&page=1")
   echo '[{"number":42,"html_url":"https://gitea.com/acme/widgets/pulls/42","title":"Widgets","state":"open","mergeable":true,"head":{"ref":"feature","sha":"abc"},"base":{"ref":"main"}}]';;
 "pr merge "*) printf '%s\n' "$@" > ../argv;;
 *) exit 1;;
esac
"#;

async fn request(dir: &Path, host: &str, mut message: Value, response: &str) -> Value {
    git(dir, &["init", "--bare", "-b", "main", "origin.git"]);
    git(dir, &["init", "-b", "main", "repo"]);
    let repo = dir.join("repo");
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    git(&repo, &["commit", "--allow-empty", "-m", "base"]);
    git(&repo, &["switch", "-c", "feature"]);
    git(&repo, &["commit", "--allow-empty", "-m", "feature"]);
    // Identify the forge by its fetch URL, block SSH and route pushes locally.
    git(&repo, &["config", "core.sshCommand", "false"]);
    let url = format!("git@{host}:acme/widgets.git");
    git(&repo, &["remote", "add", "origin", &url]);
    git(
        &repo,
        &["remote", "set-url", "--push", "origin", "../origin.git"],
    );

    let (config, mut integrations) = offline(&dir.join("home"));
    integrations.gh_program = dir.join("gh");
    integrations.glab_program = dir.join("glab");
    integrations.tea_program = dir.join("tea");
    for (path, script) in [
        (&integrations.gh_program, GH),
        (&integrations.glab_program, GLAB),
        (&integrations.tea_program, TEA),
    ] {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    message["cwd"] = json!(repo);
    if dir.join("next-facts").exists() {
        let cached = client
            .request(
                json!({"type":"checkout_pr_status_request","cwd":repo}),
                "checkout_pr_status_response",
            )
            .await;
        assert_eq!(
            cached["status"]["github"]["mergeStateStatus"], "CLEAN",
            "{cached}"
        );
        fs::rename(dir.join("next-facts"), dir.join("facts")).unwrap();
    }
    let reply = client.request(message, response).await;
    assert_eq!(reply["cwd"], json!(repo));
    daemon.shutdown().await.unwrap();
    reply
}

async fn create(dir: &Path, host: &str) -> Value {
    let reply = request(
        dir,
        host,
        json!({"type":"checkout_pr_create_request","title":" Add widgets ",
            "body":" Detailed description ","baseRef":"main"}),
        "checkout_pr_create_response",
    )
    .await;
    assert_eq!(reply.get("error"), Some(&Value::Null), "{reply}");
    assert!(reply.get("success").is_none());
    assert_eq!(
        git(&dir.join("repo"), &["config", "branch.feature.remote"]),
        "origin"
    );
    reply
}

#[tokio::test]
async fn github_create_pushes_first_and_preserves_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let reply = create(dir.path(), "github.com").await;
    assert_eq!(reply["url"], "https://github.com/acme/widgets/pull/7");
    assert_eq!(reply["number"], 7);
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "api\n-X\nPOST\nrepos/acme/widgets/pulls\n-f\ntitle=Add widgets\n-f\nhead=feature\n-f\nbase=main\n-f\nbody=Detailed description\n"
    );
}

#[tokio::test]
async fn github_create_failure_omits_title_and_body() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("fail-create"), "").unwrap();
    let reply = request(
        dir.path(),
        "github.com",
        json!({"type":"checkout_pr_create_request","title":"private title",
            "body":"private body","baseRef":"main"}),
        "checkout_pr_create_response",
    )
    .await;
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("gh api failed"));
    assert!(!message.contains("creation rejected"));
    assert!(!message.contains("private title"));
    assert!(!message.contains("private body"));
}

#[tokio::test]
async fn gitlab_create_extracts_url_and_iid() {
    let dir = tempfile::tempdir().unwrap();
    let reply = create(dir.path(), "gitlab.com").await;
    assert_eq!(
        reply["url"],
        "https://gitlab.com/acme/widgets/-/merge_requests/42"
    );
    assert_eq!(reply["number"], 42);
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "mr\ncreate\n--title\nAdd widgets\n--description\nDetailed description\n--source-branch\nfeature\n--target-branch\nmain\n--yes\n"
    );
}

async fn merge(dir: &Path, state: &str) -> Value {
    let facts = json!({"data":{"repository":{
        "squashMergeAllowed":true,
        "pullRequest":{"mergeStateStatus":state}
    }}});
    if state != "CLEAN" {
        fs::write(dir.join("next-facts"), facts.to_string()).unwrap();
    }
    fs::write(dir.join("facts"), facts.to_string().replace(state, "CLEAN")).unwrap();
    request(
        dir,
        "github.com",
        json!({"type":"checkout_pr_merge_request","mergeMethod":"squash"}),
        "checkout_pr_merge_response",
    )
    .await
}

#[tokio::test]
async fn github_merge_uses_current_pr_and_requested_method() {
    let dir = tempfile::tempdir().unwrap();
    let reply = merge(dir.path(), "CLEAN").await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply.get("error"), Some(&Value::Null));
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "pr\nmerge\nhttps://github.com/acme/widgets/pull/7\n--squash\n"
    );
}

#[tokio::test]
async fn github_merge_targets_verified_parent_pr_url() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("fork"), "").unwrap();
    let reply = merge(dir.path(), "CLEAN").await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "pr\nmerge\nhttps://github.com/upstream/widgets/pull/7\n--squash\n"
    );
}

#[tokio::test]
async fn github_merge_rejects_blocked_pr_despite_cached_clean_status() {
    let dir = tempfile::tempdir().unwrap();
    let reply = merge(dir.path(), "BLOCKED").await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "UNKNOWN");
    assert_eq!(
        reply["error"]["message"],
        "GitHub does not report this pull request as ready for direct merge"
    );
    assert!(!dir.path().join("argv").exists());
}

#[tokio::test]
async fn gitlab_merge_disables_auto_merge_and_requests_rebase() {
    let dir = tempfile::tempdir().unwrap();
    let reply = request(
        dir.path(),
        "gitlab.com",
        json!({"type":"checkout_pr_merge_request","mergeMethod":"rebase"}),
        "checkout_pr_merge_response",
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "mr\nmerge\n42\n--auto-merge=false\n--yes\n--rebase\n"
    );
}

#[tokio::test]
async fn gitea_create_and_merge() {
    let dir = tempfile::tempdir().unwrap();
    let reply = create(dir.path(), "gitea.com").await;
    assert_eq!(reply["url"], "https://gitea.com/acme/widgets/pulls/42");
    assert_eq!(reply["number"], 42);
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "pr\ncreate\n--title\nAdd widgets\n--description\nDetailed description\n--head\nfeature\n--base\nmain\n--login\ngitea.com\n--repo\nacme/widgets\n"
    );

    let dir = tempfile::tempdir().unwrap();
    let reply = request(
        dir.path(),
        "gitea.com",
        json!({"type":"checkout_pr_merge_request","mergeMethod":"squash"}),
        "checkout_pr_merge_response",
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        fs::read_to_string(dir.path().join("argv")).unwrap(),
        "pr\nmerge\n42\n--style\nsquash\n--login\ngitea.com\n--repo\nacme/widgets\n"
    );
}
