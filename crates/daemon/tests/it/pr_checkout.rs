//! Real local change request refs with fake forge CLIs.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use crate::workspace_rpc::{Client, offline};
use paseo_daemon::{DaemonHandle, start_daemon_with_integrations};
use serde_json::{Value, json};
use tempfile::TempDir;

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

struct Fixture {
    root: TempDir,
    repo: PathBuf,
    tip: String,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new(fork: bool) -> Self {
        Self::with_command(fork, None).await
    }

    async fn with_command(fork: bool, command: Option<PathBuf>) -> Self {
        Self::with_forge(fork, command, false).await
    }

    async fn with_forge(fork: bool, command: Option<PathBuf>, gitlab: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        git(dir, &["init", "-b", "main", "seed"]);
        let seed = dir.join("seed");
        git(&seed, &["config", "user.name", "Test"]);
        git(&seed, &["config", "user.email", "test@example.invalid"]);
        fs::write(
            seed.join("paseo.json"),
            r#"{"worktree":{"setup":"echo ready > setup-marker","servicePorts":{"portScript":"./pick"}},"scripts":{"check":{"type":"service","command":"touch script-marker"}}}"#,
        )
        .unwrap();
        fs::write(
            seed.join("pick"),
            "#!/bin/sh\ntouch port-marker\necho 32123\n",
        )
        .unwrap();
        fs::set_permissions(seed.join("pick"), fs::Permissions::from_mode(0o755)).unwrap();
        git(&seed, &["add", "paseo.json", "pick"]);
        git(&seed, &["commit", "-m", "base"]);
        git(dir, &["clone", "--bare", "seed", "widgets.git"]);
        git(dir, &["clone", "widgets.git", "repo"]);
        // The source clone knows only main. The PR commit must be fetched.
        git(&seed, &["commit", "--allow-empty", "-m", "PR head"]);
        let tip = git(&seed, &["rev-parse", "HEAD"]);
        let origin = dir.join("widgets.git");
        let head = if gitlab {
            "HEAD:refs/merge-requests/7/head"
        } else {
            "HEAD:refs/pull/7/head"
        };
        git(&origin, &["fetch", "../seed", head]);
        if !fork {
            git(&origin, &["update-ref", "refs/heads/feature", &tip]);
        }
        let repo = dir.join("repo");
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        let (config, mut integrations) = offline(&dir.join("home"));
        if let Some(command) = command {
            fs::create_dir_all(&config.paseo_home).unwrap();
            fs::write(
                config.paseo_home.join("config.json"),
                json!({
                    "agents":{"providers":{"claude":{"command":[command]}}}
                })
                .to_string(),
            )
            .unwrap();
        }
        let response = json!({"data":{"repository":{"pullRequest":{
            "number":7,"headRefName":"feature","baseRefName":"main",
            "isCrossRepository":fork,
            "headRepositoryOwner":{"login":if fork {"Dev"} else {"Acme"}},
            "headRepository":{"url":origin}
        }}}});
        integrations.gh_program = dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/argv"
case "$1 $2" in
 "repo view") echo '{{"owner":{{"login":"Acme"}},"name":"widgets","defaultBranchRef":{{"name":"main"}}}}';;
 "api graphql") echo '{response}';;
 "api --hostname") exit 0;;
 *) exit 1;;
esac
"#
        );
        fs::write(&integrations.gh_program, script).unwrap();
        fs::set_permissions(&integrations.gh_program, fs::Permissions::from_mode(0o755)).unwrap();
        if gitlab {
            // Serve the GitLab SSH URL from the local bare repository.
            git(
                &repo,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "git@gitlab.com:Acme/widgets.git",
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
            integrations.glab_program = dir.join("glab");
            let mr = json!({"iid":7,"title":"New feature","source_branch":"feature",
                "target_branch":"main","source_project_id":if fork {2} else {1},"target_project_id":1});
            fs::write(
                &integrations.glab_program,
                format!(
                    r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/glab-argv"
[ "$*" = "mr view 7 -F json --repo gitlab.com/Acme/widgets" ] || exit 1
echo '{mr}'
"#
                ),
            )
            .unwrap();
            fs::set_permissions(
                &integrations.glab_program,
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let daemon = start_daemon_with_integrations(config, integrations)
            .await
            .unwrap();
        let client = setup_client(&daemon, false, true).await;
        Self {
            root,
            repo,
            tip,
            daemon,
            client,
        }
    }

    async fn create(&mut self, mut source: Value) -> Value {
        source["kind"] = json!("worktree");
        source["cwd"] = json!(self.repo);
        self.client
            .request(
                json!({"type":"workspace.create.request","source":source}),
                "workspace.create.response",
            )
            .await
    }

    fn check_head(&self, reply: &Value, branch: &str) -> PathBuf {
        assert_eq!(reply["error"], Value::Null, "{reply}");
        let path = PathBuf::from(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
        assert_eq!(git(&path, &["rev-parse", "HEAD"]), self.tip);
        assert_eq!(git(&path, &["branch", "--show-current"]), branch);
        let argv = fs::read_to_string(self.root.path().join("argv")).unwrap();
        assert!(
            argv.contains("repo view")
                && argv.contains("api graphql")
                && argv.contains("-F number=7"),
            "{argv}"
        );
        assert!(!argv.contains("pr checkout"));
        path
    }

    async fn check_fork(&mut self, reply: &Value, branch: &str) {
        assert_eq!(
            reply["setupSkippedReason"],
            "Scripts are blocked for PR #7 from Dev/widgets. Run setup to allow them."
        );
        let path = self.check_head(reply, branch);
        let meta = metadata(&path);
        assert_eq!(
            meta["changeRequestLookupTarget"],
            json!({"headRef":"feature","localBranchName":branch,"changeRequestNumber":7,"headRepositoryOwner":"Dev"})
        );
        let expected = json!({"kind":"change_request","forge":"github","number":7,"headRepository":"Dev/widgets"});
        assert_eq!(meta["untrustedSource"], expected);
        let id = &reply["workspace"]["id"];
        let records: Vec<Value> = serde_json::from_slice(
            &fs::read(self.root.path().join("home/projects/workspaces.v2.json")).unwrap(),
        )
        .unwrap();
        let record = records.iter().find(|r| r["workspaceId"] == *id).unwrap();
        assert_eq!(record["untrustedSource"], expected);
        assert_eq!(
            git(&path, &["config", &format!("branch.{branch}.pushRemote")]),
            "paseo-pr-7"
        );
        assert_eq!(
            git(&path, &["config", "remote.paseo-pr-7.push"]),
            "HEAD:refs/heads/feature"
        );
        let snapshot = setup_status(&mut self.client, id).await;
        assert_eq!(snapshot["status"], "blocked", "{snapshot}");
        assert_eq!(snapshot["blockedSource"], expected);
        assert_eq!(snapshot["detail"]["commands"], json!([]));
        assert_eq!(snapshot["detail"]["log"], "");
        assert_eq!(snapshot["error"], Value::Null);
        assert!(!path.join("setup-marker").exists());
    }
}

async fn setup_client(daemon: &DaemonHandle, observe: bool, blocked: bool) -> Client {
    Client::connect_with_capabilities(
        daemon,
        None,
        Some(json!({
            "owned_subscriptions": true,
            "workspace_setup_blocked": blocked,
            "workspace_setup_observation": observe,
        })),
    )
    .await
    .0
}

async fn setup_status(client: &mut Client, id: &Value) -> Value {
    client
        .request(
            json!({"type":"workspace_setup_status_request","workspaceId":id}),
            "workspace_setup_status_response",
        )
        .await["snapshot"]
        .clone()
}

fn metadata(path: &Path) -> Value {
    let dir = git(path, &["rev-parse", "--absolute-git-dir"]);
    serde_json::from_slice(&fs::read(Path::new(&dir).join("paseo/worktree.json")).unwrap()).unwrap()
}

fn source() -> Value {
    json!({"kind":"change_request","forge":"github","number":7})
}

#[tokio::test]
async fn checkout_source_takes_precedence_and_tracks_head() {
    let mut f = Fixture::new(false).await;
    f.client
        .request(
            json!({"type":"session.events.set_subscription.request","events":["workspace_setup_progress"]}),
            "session.events.set_subscription.response",
        )
        .await;
    let reply = f
        .create(json!({"action":"checkout","checkoutSource":source(),"githubPrNumber":99}))
        .await;
    let path = f.check_head(&reply, "feature");
    assert_eq!(
        git(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/feature"
    );
    let meta = metadata(&path);
    assert_eq!(
        meta["changeRequestLookupTarget"],
        json!({"headRef":"feature","localBranchName":"feature","changeRequestNumber":7})
    );
    assert!(meta.get("untrustedSource").is_none());
    assert!(meta.get("firstAgentBranchAutoName").is_none());
    loop {
        let event = f.client.event("workspace_setup_progress").await;
        if event["status"] != "running" {
            assert_eq!(event["status"], "completed", "{event}");
            break;
        }
    }
    assert!(path.join("setup-marker").exists());
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_number_implies_checkout() {
    let mut f = Fixture::new(false).await;
    let reply = f.create(json!({"githubPrNumber":7})).await;
    f.check_head(&reply, "feature");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn directory_workspaces_share_the_fork_script_block() {
    let mut f = Fixture::new(true).await;
    let fork = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&fork, "dev/feature").await;
    let root = Path::new(fork["workspace"]["workspaceDirectory"].as_str().unwrap());
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::copy(root.join("paseo.json"), nested.join("paseo.json")).unwrap();
    for path in [root, nested.as_path()] {
        let directory = f.client.request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":path}}),
            "workspace.create.response",
        ).await;
        let id = &directory["workspace"]["id"];
        assert!(id.is_string(), "{directory}");
        assert_ne!(*id, fork["workspace"]["id"]);
        let script = f.client.request(
            json!({"type":"workspace.script.start.request","workspaceId":id,"scriptName":"check"}),
            "workspace.script.start.response",
        ).await;
        assert_eq!(script["error"], fork["setupSkippedReason"], "{script}");
        assert!(!path.join("script-marker").exists());
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_without_setup_commands_clears_the_subscribed_descriptor() {
    let mut f = Fixture::new(true).await;
    let fork = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&fork, "dev/feature").await;
    let id = &fork["workspace"]["id"];
    let root = Path::new(fork["workspace"]["workspaceDirectory"].as_str().unwrap());
    fs::write(root.join("paseo.json"), "{}").unwrap();

    // Connect after creation so only updates from approval can satisfy the assertion.
    let mut observer = setup_client(&f.daemon, false, true).await;
    let list = observer
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    let before = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == *id)
        .unwrap();
    assert_eq!(before["setupStatus"], "blocked", "{before}");
    observer
        .request(
            json!({"type":"session.events.set_subscription.request","events":["workspace_setup_progress"]}),
            "session.events.set_subscription.response",
        )
        .await;
    let run = f
        .client
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":id}),
            "workspace.setup.run.response",
        )
        .await;
    assert_eq!(run["started"], true, "{run}");
    let event = observer.event("workspace_update").await;
    assert_eq!(event["workspace"]["id"], *id, "{event}");
    assert!(event["workspace"]["setupStatus"].is_null(), "{event}");
    loop {
        let progress = observer.event("workspace_setup_progress").await;
        if progress["status"] != "running" {
            assert_eq!(progress["status"], "completed", "{progress}");
            break;
        }
    }
    let snapshot = setup_status(&mut f.client, id).await;
    assert_eq!(snapshot["status"], "completed", "{snapshot}");
    assert_eq!(snapshot["detail"]["commands"], json!([]));
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn fork_checkout_blocks_automation_until_approved_after_restart() {
    let mut f = Fixture::new(true).await;
    let reply = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&reply, "dev/feature").await;
    let id = &reply["workspace"]["id"];
    let path = Path::new(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    drop(f.client);
    f.daemon.shutdown().await.unwrap();

    let home = f.root.path().join("home");
    let daemon = crate::workspace_rpc::start(&home).await;
    let mut client = setup_client(&daemon, true, true).await;
    let blocked = setup_status(&mut client, id).await;
    assert_eq!(blocked["status"], "blocked", "{blocked}");
    assert_eq!(blocked["blockedSource"], metadata(path)["untrustedSource"]);
    let subscription = client
        .request(
            json!({"type":"workspace.setup.subscribe.request","workspaceId":id}),
            "workspace.setup.subscribe.response",
        )
        .await;
    assert_eq!(subscription["snapshot"], blocked);
    let script = client
        .request(
            json!({"type":"workspace.script.start.request","workspaceId":id,"scriptName":"check"}),
            "workspace.script.start.response",
        )
        .await;
    assert_eq!(
        script["error"],
        "Scripts are blocked for PR #7 from Dev/widgets. Run setup to allow them."
    );
    let legacy = client
        .request(
            json!({"type":"start_workspace_script_request","workspaceId":id,"scriptName":"check"}),
            "start_workspace_script_response",
        )
        .await;
    assert_eq!(legacy["error"], script["error"]);
    assert!(path.join("pick").exists());
    assert!(!path.join("port-marker").exists());
    assert!(!path.join("script-marker").exists());
    assert!(!path.join("setup-marker").exists());

    // A metadata failure must leave the registry blocked and approval retryable.
    let admin = git(path, &["rev-parse", "--absolute-git-dir"]);
    let file = Path::new(&admin).join("paseo/worktree.json");
    let original = fs::read(&file).unwrap();
    fs::write(&file, b"{").unwrap();
    let rejected = client
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":id}),
            "workspace.setup.run.response",
        )
        .await;
    assert_eq!(rejected["started"], false, "{rejected}");
    assert!(rejected["error"].is_string());
    assert_eq!(setup_status(&mut client, id).await, blocked);
    assert!(!path.join("setup-marker").exists());
    fs::write(&file, original).unwrap();

    let run = client
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":id}),
            "workspace.setup.run.response",
        )
        .await;
    assert_eq!(run["started"], true, "{run}");
    assert_eq!(run["error"], Value::Null);
    loop {
        let event = client.event("workspace_setup_progress").await;
        if event["status"] != "running" {
            assert_eq!(event["status"], "completed", "{event}");
            break;
        }
    }
    let completed = setup_status(&mut client, id).await;
    assert_eq!(completed["status"], "completed");
    assert!(completed.get("blockedSource").is_none());
    assert!(path.join("setup-marker").exists());
    assert!(metadata(path).get("untrustedSource").is_none());
    let records: Vec<Value> =
        serde_json::from_slice(&fs::read(home.join("projects/workspaces.v2.json")).unwrap())
            .unwrap();
    let record = records.iter().find(|r| r["workspaceId"] == *id).unwrap();
    assert!(record.get("untrustedSource").is_none());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn paseo_request_handles_fork_prefix_collision_and_skips_setup() {
    let mut f = Fixture::new(true).await;
    git(&f.repo, &["branch", "dev"]);
    let reply = f
        .client
        .request(
            json!({
                "type":"create_paseo_worktree_request","cwd":f.repo,
                "action":"checkout","checkoutSource":source()
            }),
            "create_paseo_worktree_response",
        )
        .await;
    f.check_fork(&reply, "dev-1/feature").await;
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn bare_fork_head_blocks_branch_off_and_checkout() {
    let mut f = Fixture::new(true).await;
    let fork = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&fork, "dev/feature").await;
    // Only the fork remote has feature. Keep origin's refs/heads/feature absent.
    git(
        &f.repo,
        &["update-ref", "refs/remotes/paseo-pr-7/feature", &f.tip],
    );
    for (request, branch) in [
        (
            json!({"action":"branch-off","refName":"feature","branchName":"stacked"}),
            "stacked",
        ),
        (json!({"action":"checkout","refName":"feature"}), "feature"),
    ] {
        let reply = f.create(request).await;
        let path = f.check_head(&reply, branch);
        assert_eq!(reply["setupSkippedReason"], fork["setupSkippedReason"]);
        let status = setup_status(&mut f.client, &reply["workspace"]["id"]).await;
        assert_eq!(status["status"], "blocked", "{status}");
        assert_eq!(status["blockedSource"], metadata(&path)["untrustedSource"]);
        assert_eq!(status["blockedSource"]["number"], 7);
        assert!(!path.join("setup-marker").exists());
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn branch_off_uses_fetched_pull_ref() {
    let mut f = Fixture::new(false).await;
    let reply = f
        .create(json!({"action":"branch-off","branchName":"stacked","checkoutSource":source()}))
        .await;
    f.check_head(&reply, "stacked");
    assert_eq!(
        git(&f.repo, &["rev-parse", "refs/paseo/change-requests/7"]),
        f.tip
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_checkout_requires_a_target() {
    let mut f = Fixture::new(false).await;
    let reply = f.create(json!({"action":"checkout"})).await;
    assert_eq!(
        reply["error"], r#"action "checkout" requires refName or checkoutSource"#,
        "{reply}"
    );
    assert!(reply["workspace"].is_null());
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_checkout_pr_uses_resolved_worktree() {
    let fake = crate::fake_claude::find().expect("fake Claude binary");
    let mut f = Fixture::with_command(false, Some(fake)).await;
    let reply = f
        .client
        .request(
            json!({
                "type":"agent.create.request",
                "config":{"cwd":f.repo,"provider":"claude"},
                "worktree":{"mode":"checkout-pr","prNumber":7}
            }),
            "agent.create.response",
        )
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let cwd = Path::new(reply["agent"]["cwd"].as_str().unwrap());
    assert_eq!(git(cwd, &["branch", "--show-current"]), "feature");
    assert_eq!(git(cwd, &["rev-parse", "HEAD"]), f.tip);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn gitlab_merge_request_checkout_and_fork_gate() {
    for fork in [true, false] {
        let mut f = Fixture::with_forge(fork, None, true).await;
        let reply = f
            .create(json!({"action":"checkout","checkoutSource":{
                "kind":"change_request","forge":"gitlab","number":7,"projectPath":"Acme/widgets"
            }}))
            .await;
        assert_eq!(reply["error"], Value::Null, "{reply}");
        let path = PathBuf::from(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
        assert!(path.ends_with("feature"), "{path:?}");
        assert_eq!(git(&path, &["rev-parse", "HEAD"]), f.tip);
        assert_eq!(git(&path, &["branch", "--show-current"]), "feature");
        let meta = metadata(&path);
        if fork {
            let expected = json!({"kind":"change_request","forge":"gitlab","number":7,"headRepository":"unknown repository"});
            assert_eq!(meta["untrustedSource"], expected);
            let status = setup_status(&mut f.client, &reply["workspace"]["id"]).await;
            assert_eq!(status["status"], "blocked");
            assert_eq!(status["blockedSource"], expected);
            assert!(!path.join("setup-marker").exists());
        } else {
            assert!(meta.get("untrustedSource").is_none());
            assert_eq!(
                git(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
                "origin/feature"
            );
        }
        f.daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn gitlab_checkout_pins_origin_with_upstream_present() {
    let mut f = Fixture::with_forge(true, None, true).await;
    git(&f.repo, &["remote", "add", "upstream", "../seed"]);
    git(
        &f.repo,
        &["update-ref", "refs/merge-requests/7/head", "HEAD"],
    );
    git(&f.repo, &["push", "upstream", "refs/merge-requests/7/head"]);
    let reply = f
        .create(json!({"action":"checkout","checkoutSource":{
            "kind":"change_request","forge":"gitlab","number":7
        }}))
        .await;
    assert_eq!(reply["error"], Value::Null, "{reply}");
    let path = PathBuf::from(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), f.tip);
    let args = fs::read_to_string(f.root.path().join("glab-argv")).unwrap();
    assert!(
        args.lines()
            .any(|line| line == "mr view 7 -F json --repo gitlab.com/Acme/widgets"),
        "{args}"
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn forge_errors_precede_pr_lookup() {
    let mut f = Fixture::new(false).await;
    let reply = f
        .create(json!({"checkoutSource":{"kind":"change_request","forge":"other","number":7}}))
        .await;
    assert_eq!(
        reply["error"], "Checkout from change request is not supported for other yet",
        "{reply}"
    );
    git(
        &f.repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/Acme/widgets.git",
        ],
    );
    let reply = f.create(json!({"checkoutSource":source()})).await;
    assert_eq!(
        reply["error"], "Checkout source is for github, but this workspace resolved to gitlab",
        "{reply}"
    );
    assert!(!f.root.path().join("argv").exists());
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn ordinary_checkout_and_branch_off_inherit_fork_block() {
    let mut f = Fixture::new(true).await;
    let fork = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&fork, "dev/feature").await;
    let expected = metadata(Path::new(
        fork["workspace"]["workspaceDirectory"].as_str().unwrap(),
    ))["untrustedSource"]
        .clone();
    for (request, branch) in [
        (
            json!({"action":"checkout","refName":"dev/feature"}),
            "dev/feature-1",
        ),
        (
            json!({"action":"branch-off","refName":"refs/heads/dev/feature","branchName":"review"}),
            "review",
        ),
    ] {
        let reply = f.create(request).await;
        let path = f.check_head(&reply, branch);
        assert_eq!(metadata(&path)["untrustedSource"], expected);
        assert_eq!(reply["setupSkippedReason"], fork["setupSkippedReason"]);
        let id = &reply["workspace"]["id"];
        let records: Vec<Value> = serde_json::from_slice(
            &fs::read(f.root.path().join("home/projects/workspaces.v2.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            records.iter().find(|r| r["workspaceId"] == *id).unwrap()["untrustedSource"],
            expected
        );
        let snapshot = setup_status(&mut f.client, id).await;
        assert_eq!(snapshot["status"], "blocked", "{snapshot}");
        assert_eq!(snapshot["blockedSource"], expected);
        assert!(!path.join("setup-marker").exists());
    }
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn pr_branch_collision_keeps_fetched_tip() {
    let mut f = Fixture::new(false).await;
    git(&f.repo, &["branch", "stacked"]);
    let reply = f
        .create(json!({"action":"branch-off","branchName":"stacked","checkoutSource":source()}))
        .await;
    f.check_head(&reply, "stacked-1");
    assert_eq!(
        git(&f.repo, &["rev-parse", "stacked"]),
        git(&f.repo, &["rev-parse", "main"])
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn suffixed_checkout_tracks_and_pushes_to_serving_remote() {
    let mut f = Fixture::new(false).await;
    git(&f.repo, &["remote", "rename", "origin", "upstream"]);
    git(&f.repo, &["remote", "add", "origin", "../seed"]);
    git(&f.repo, &["branch", "feature"]);
    let reply = f.create(json!({"checkoutSource":source()})).await;
    let path = f.check_head(&reply, "feature-1");
    assert_eq!(
        git(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "upstream/feature"
    );
    assert_eq!(
        git(&path, &["remote", "get-url", "--push", "paseo-pr-7"]),
        git(&path, &["remote", "get-url", "--push", "upstream"])
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn blocked_projection_is_per_connection_and_excludes_subscribe() {
    let mut f = Fixture::new(true).await;
    let mut legacy = setup_client(&f.daemon, false, false).await;
    for client in [&mut legacy, &mut f.client] {
        client.request(json!({"type":"session.events.set_subscription.request","events":["workspace_setup_progress"]}), "session.events.set_subscription.response").await;
    }
    let reply = f.create(json!({"checkoutSource":source()})).await;
    let id = &reply["workspace"]["id"];
    let mut expected = f.client.event("workspace_setup_progress").await;
    assert_eq!(expected["workspaceId"], *id);
    assert_eq!(expected["status"], "blocked");
    expected["status"] = json!("failed");
    expected["error"] = json!(
        "Workspace setup is blocked pending approval of code from a fork pull request. Update Paseo to review and run setup."
    );
    let event = legacy.event("workspace_setup_progress").await;
    expected["subscriptionId"] = event["subscriptionId"].clone();
    assert_eq!(event, expected);
    let blocked = setup_status(&mut f.client, id).await;
    assert_eq!(blocked["status"], "blocked");
    let mut failed = blocked.clone();
    failed["status"] = json!("failed");
    failed["error"] = event["error"].clone();
    assert_eq!(setup_status(&mut legacy, id).await, failed);
    let mut observer = setup_client(&f.daemon, true, false).await;
    let sub = observer
        .request(
            json!({"type":"workspace.setup.subscribe.request","workspaceId":id}),
            "workspace.setup.subscribe.response",
        )
        .await;
    assert_eq!(sub["snapshot"], blocked);
    assert_eq!(setup_status(&mut observer, id).await, failed);
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_shares_one_run_with_active_blocked_siblings() {
    let mut f = Fixture::new(true).await;
    let reply = f.create(json!({"checkoutSource":source()})).await;
    f.check_fork(&reply, "dev/feature").await;
    let id = &reply["workspace"]["id"];
    let path = Path::new(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    fs::write(
        path.join("paseo.json"),
        r#"{"worktree":{"setup":"echo ran >> setup-marker; until test -f release-setup; do sleep 0.05; done; echo output"}}"#,
    )
    .unwrap();
    drop(f.client);
    f.daemon.shutdown().await.unwrap();

    // Seed multiple registry records pointing at the same durable fork checkout.
    let home = f.root.path().join("home");
    let file = home.join("projects/workspaces.v2.json");
    let mut records: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let mut sibling = records
        .iter()
        .find(|r| r["workspaceId"] == *id)
        .unwrap()
        .clone();
    sibling["workspaceId"] = json!("sibling");
    records.push(sibling.clone());
    sibling["workspaceId"] = json!("archived");
    sibling["archivedAt"] = sibling["updatedAt"].clone();
    records.push(sibling);
    fs::write(file, serde_json::to_vec(&records).unwrap()).unwrap();
    let daemon = crate::workspace_rpc::start(&home).await;
    let mut client = setup_client(&daemon, true, true).await;
    let ids = [id.clone(), json!("sibling")];
    let mut tags = vec![];
    for key in &ids {
        let sub = client
            .request(
                json!({"type":"workspace.setup.subscribe.request","workspaceId":key}),
                "workspace.setup.subscribe.response",
            )
            .await;
        assert_eq!(sub["snapshot"]["status"], "blocked");
        tags.push(sub["subscriptionId"].clone());
    }
    let run = client
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":id}),
            "workspace.setup.run.response",
        )
        .await;
    assert_eq!(run["started"], true, "{run}");
    let mut other = setup_client(&daemon, true, true).await;
    let duplicate = other
        .request(
            json!({"type":"workspace.setup.run.request","workspaceId":"sibling"}),
            "workspace.setup.run.response",
        )
        .await;
    fs::write(path.join("release-setup"), "").unwrap();
    assert_eq!(duplicate["started"], false, "{duplicate}");
    assert_eq!(duplicate["error"], "Workspace setup already running");
    let mut streams = [vec![], vec![]];
    let mut done = [false; 2];
    while !done.iter().all(|v| *v) {
        let mut event = client.event("workspace_setup_progress").await;
        let i = ids
            .iter()
            .position(|key| *key == event["workspaceId"])
            .unwrap();
        assert_eq!(event["subscriptionId"], tags[i]);
        assert!(!done[i]);
        done[i] = event["status"] != "running";
        event.as_object_mut().unwrap().remove("subscriptionId");
        event.as_object_mut().unwrap().remove("workspaceId");
        streams[i].push(event);
    }
    assert_eq!(streams[0], streams[1]);
    assert!(
        streams[0]
            .iter()
            .any(|e| e["detail"]["commands"][0]["status"] == "running"
                && e["detail"]["commands"][0]["log"] == "output\n")
    );
    let last = streams[0].last().unwrap();
    assert_eq!(last["status"], "completed");
    for key in &ids {
        assert_eq!(setup_status(&mut client, key).await, *last);
    }
    assert_eq!(
        setup_status(&mut client, &json!("archived")).await,
        Value::Null
    );
    assert_eq!(
        fs::read_to_string(path.join("setup-marker")).unwrap(),
        "ran\n"
    );
    daemon.shutdown().await.unwrap();
}
