use std::{fs, path::Path, process::Command, time::Duration};

use crate::workspace_rpc::{Client, start};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use tempfile::TempDir;

// The Boa plugin host lacks node:fs and node:child_process. Inspect the captured
// payloads over RPC and let the test run git on behalf of a pending manager.
const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
const inspect = defineRpc({name: "inspect", input: z.string(), output: z.string()});
export default function contribute(server) {
    const events = {};
    let complete;
    server.handle(inspect, path => {
        if (path) complete({type:events.restore ? "restored" : "created", path});
        return JSON.stringify(events);
    });
    server.addHook("worktree.create.before", ({request}) => {
        events.before = request;
        switch (request.branch) {
            case "rename": return {...request, branch:"renamed"};
            case "reject": throw new Error("blocked before");
            case "invalid": return {...request, repoRoot:request.path};
        }
    });
    server.addHook("worktree.create.after", event => {
        events.after = event;
        if (event.worktree.branch.endsWith("abort")) throw new Error("blocked after");
    });
    server.registerWorktreeManager({
        create(request) {
            events.create = request;
            if (request.branch === "reuse") {
                return {type:"created", path: request.repoRoot + "/linked"};
            }
            if (request.branch === "managed") {
                return new Promise((resolve, reject) => {
                    complete = resolve;
                    setTimeout(() => reject(new Error("git helper timed out")), 10000);
                });
            }
        },
        restore(request) {
            events.restore = request;
            switch (request.target.branch) {
                case "decline": return null;
                case "throw": throw new Error("restore failed");
                case "invalid": return {type:"created", path:request.path};
            }
            return new Promise((resolve, reject) => {
                complete = resolve;
                setTimeout(() => reject(new Error("git helper timed out")), 10000);
            });
        },
        remove(request) {
            events.remove = request;
            // Decline to let the daemon remove the checkout.
        }
    });
    return () => {};
}
"#;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn setup() -> (TempDir, TempDir, DaemonHandle, Client) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    fs::write(
        home.path().join("config.json"),
        r#"{"version":1,"pluginsEnabled":true}"#,
    )
    .unwrap();
    let plugin = home.path().join("source");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"worktree-test","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    fs::write(plugin.join("index.server.ts"), SOURCE).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let reply = client
        .request(
            json!({"type":"plugin.directory.install.request","path":plugin}),
            "plugin.directory.install.response",
        )
        .await;
    assert_eq!(reply["plugin"]["status"], "running", "{reply}");
    (home, repo, daemon, client)
}

async fn inspect(client: &mut Client, path: &str) -> Value {
    let reply = client
        .request(
            json!({"type":"plugin.rpc.invoke.request", "pluginId":"worktree-test",
                   "method":"inspect", "input":path}),
            "plugin.rpc.invoke.response",
        )
        .await;
    serde_json::from_str(reply["output"].as_str().unwrap()).unwrap()
}

async fn create(client: &mut Client, repo: &Path, slug: &str) -> Value {
    client
        .request(
            json!({"type":"create_paseo_worktree_request","cwd":repo,"action":"branch-off",
                   "refName":"main","worktreeSlug":slug}),
            "create_paseo_worktree_response",
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn before_renames_manager_declines_and_after_observes_created_worktree() {
    let (_home, repo, daemon, mut client) = setup().await;
    let reply = create(&mut client, repo.path(), "rename").await;
    assert!(reply["error"].is_null(), "{reply}");
    let path = Path::new(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(path, &["branch", "--show-current"]), "renamed");
    let events = inspect(&mut client, "").await;
    assert_eq!(events["before"]["kind"], "branch-off");
    assert_eq!(events["before"]["branch"], "rename");
    assert_eq!(events["before"]["baseRef"], "refs/heads/main");
    assert_eq!(events["create"]["branch"], "renamed");
    assert_eq!(events["create"]["untrusted"], false);
    assert_eq!(
        events["after"],
        json!({"worktree":{
            "path":path, "branch":"renamed", "sourceCheckout":repo.path().canonicalize().unwrap(), "untrusted":false
        }})
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_errors_reject_or_roll_back_the_checkout() {
    let (_home, repo, daemon, mut client) = setup().await;
    let original = git(repo.path(), &["worktree", "list", "--porcelain"]);
    for (slug, message) in [
        ("reject", "worktree.create.before failed: blocked before"),
        ("invalid", "cannot change repoRoot or sourceCheckout"),
        ("abort", "worktree.create.after failed: blocked after"),
    ] {
        let reply = create(&mut client, repo.path(), slug).await;
        assert!(
            reply["error"].as_str().unwrap().contains(message),
            "{reply}"
        );
        assert!(reply["workspace"].is_null());
        let events = inspect(&mut client, "").await;
        assert!(!Path::new(events["before"]["path"].as_str().unwrap()).exists());
        assert_eq!(events.get("create").is_some(), slug == "abort");
        assert_eq!(events.get("after").is_some(), slug == "abort");
        assert_eq!(
            git(repo.path(), &["worktree", "list", "--porcelain"]),
            original
        );
    }
    daemon.shutdown().await.unwrap();
}

async fn managed_create(
    daemon: &DaemonHandle,
    client: &mut Client,
    repo: &Path,
    target: &Path,
    branch: &str,
) -> Value {
    let mut helper = Client::connect(daemon, None).await;
    let git_helper = async {
        loop {
            let events = inspect(&mut helper, "").await;
            if events["create"]["branch"] == "managed" {
                git(
                    repo,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        branch,
                        target.to_str().unwrap(),
                        events["create"]["baseRef"].as_str().unwrap(),
                    ],
                );
                inspect(&mut helper, target.to_str().unwrap()).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let (reply, helper_result) = tokio::join!(
        create(client, repo, "managed"),
        tokio::time::timeout(Duration::from_secs(10), git_helper)
    );
    helper_result.expect("manager should request git worktree add");
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_checkout_uses_actual_branch_and_delegates_archive() {
    let (home, repo, daemon, mut client) = setup().await;
    let target = home.path().canonicalize().unwrap().join("external");
    let reply = managed_create(&daemon, &mut client, repo.path(), &target, "actual").await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["workspace"]["workspaceDirectory"], json!(target));
    assert_eq!(
        inspect(&mut client, "").await["after"]["worktree"]["branch"],
        "actual"
    );
    let admin = git(&target, &["rev-parse", "--absolute-git-dir"]);
    let metadata: Value =
        serde_json::from_slice(&fs::read(Path::new(&admin).join("paseo/worktree.json")).unwrap())
            .unwrap();
    assert_eq!(metadata["worktreeManagerPluginId"], "worktree-test");
    assert!(metadata.get("firstAgentBranchAutoName").is_none());
    let archived = client
        .request(
            json!({"type":"paseo_worktree_archive_request","scope":"worktree","worktreePath":target}),
            "paseo_worktree_archive_response",
        )
        .await;
    assert_eq!(archived["success"], true, "{archived}");
    let events = inspect(&mut client, "").await;
    assert_eq!(events["remove"]["reason"], "archive");
    assert_eq!(events["remove"]["branch"], "actual");
    assert!(!target.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_directory_workspace_delegates_archive_to_checkout_manager() {
    let (home, repo, daemon, mut client) = setup().await;
    let target = home.path().canonicalize().unwrap().join("external");
    let managed = managed_create(&daemon, &mut client, repo.path(), &target, "actual").await;
    assert!(managed["error"].is_null(), "{managed}");
    let sibling = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":target}}),
            "workspace.create.response",
        )
        .await;
    assert!(sibling["error"].is_null(), "{sibling}");
    assert_ne!(managed["workspace"]["id"], sibling["workspace"]["id"]);
    for (reply, removed) in [(&managed, false), (&sibling, true)] {
        let archived = client
            .request(
                json!({"type":"archive_workspace_request","workspaceId":reply["workspace"]["id"]}),
                "archive_workspace_response",
            )
            .await;
        assert_eq!(archived["removedDirectory"], removed, "{archived}");
        let events = inspect(&mut client, "").await;
        assert_eq!(events.get("remove").is_some(), removed, "{events}");
    }
    assert!(!target.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_failure_delegates_manager_rollback() {
    let (home, repo, daemon, mut client) = setup().await;
    let target = home.path().canonicalize().unwrap().join("external");
    let reply = managed_create(&daemon, &mut client, repo.path(), &target, "managed-abort").await;
    assert!(
        reply["error"].as_str().unwrap().contains("blocked after"),
        "{reply}"
    );
    let events = inspect(&mut client, "").await;
    assert_eq!(events["remove"]["reason"], "rollback");
    assert_eq!(events["remove"]["force"], true);
    assert!(!target.exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_cannot_adopt_or_roll_back_a_stale_git_pointer() {
    let (_home, repo, daemon, mut client) = setup().await;
    git(
        repo.path(),
        &["worktree", "add", "-b", "existing", "original", "main"],
    );
    let linked = repo.path().join("linked");
    fs::create_dir(&linked).unwrap();
    fs::copy(repo.path().join("original/.git"), linked.join(".git")).unwrap();
    fs::write(linked.join("keep"), "local work").unwrap();
    let reply = create(&mut client, repo.path(), "reuse").await;
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("did not create a Git worktree at"),
        "{reply}"
    );
    assert_eq!(
        fs::read_to_string(linked.join("keep")).unwrap(),
        "local work"
    );
    let events = inspect(&mut client, "").await;
    assert!(events.get("after").is_none() && events.get("remove").is_none());
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_cannot_adopt_or_roll_back_an_existing_checkout() {
    let (_home, repo, daemon, mut client) = setup().await;
    git(
        repo.path(),
        &["worktree", "add", "-b", "existing", "linked", "main"],
    );
    let linked = repo.path().join("linked");
    fs::write(linked.join("keep"), "local work").unwrap();
    let reply = create(&mut client, repo.path(), "reuse").await;
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("returned an already-existing worktree"),
        "{reply}"
    );
    assert_eq!(
        fs::read_to_string(linked.join("keep")).unwrap(),
        "local work"
    );
    let events = inspect(&mut client, "").await;
    assert!(events.get("after").is_none() && events.get("remove").is_none());
    daemon.shutdown().await.unwrap();
}

async fn check_restore(branch: &str, undo: bool) {
    use paseo_core::registry::{RegistryPaths, WorkspaceRegistry};
    let (home, repo, daemon, mut client) = setup().await;
    let target = home.path().canonicalize().unwrap().join("external");
    let managed = managed_create(&daemon, &mut client, repo.path(), &target, branch).await;
    assert!(managed["error"].is_null(), "{managed}");
    let id = &managed["workspace"]["id"];
    let expected_target = if branch == "detached" {
        git(&target, &["checkout", "--detach"]);
        json!({"type":"commit", "commit":git(&target, &["rev-parse", "HEAD"])})
    } else {
        json!({"type":"branch","branch":branch})
    };
    let archive = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":id}),
            "archive_workspace_response",
        )
        .await;
    assert_eq!(archive["removedDirectory"], true, "{archive}");
    let mut helper = Client::connect(&daemon, None).await;
    let git_helper = async {
        if !matches!(branch, "actual" | "wrong" | "detached") {
            return;
        }
        loop {
            let events = inspect(&mut helper, "").await;
            if events["restore"].is_object() {
                let path = target.to_str().unwrap();
                if matches!(branch, "wrong" | "detached") {
                    git(repo.path(), &["worktree", "add", "--detach", path, "main"]);
                } else {
                    git(repo.path(), &["worktree", "add", path, branch]);
                }
                inspect(&mut helper, path).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let method = if undo {
        "workspace.archive.undo"
    } else {
        "workspace.recovery.restore"
    };
    let response_type = format!("{method}.response");
    let (reply, result) = tokio::join!(
        client.request(
            json!({"type":format!("{method}.request"),"workspaceId":id}),
            &response_type
        ),
        tokio::time::timeout(Duration::from_secs(10), git_helper)
    );
    result.unwrap();
    let events = inspect(&mut client, "").await;
    assert_eq!(
        events["restore"],
        json!({"repoRoot":repo.path().canonicalize().unwrap(),"path":target,"target":expected_target,"baseRef":"refs/heads/main","untrusted":false}),
        "{reply}"
    );
    let success = matches!(branch, "actual" | "decline" | "detached");
    assert_eq!(reply["accepted"], success, "{reply}");
    let persisted = WorkspaceRegistry::new(RegistryPaths::new(home.path()).workspaces_file)
        .get(id.as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(persisted.archived_at.as_option().is_some(), !success);
    assert_eq!(
        persisted.worktree_manager_plugin_id.as_deref(),
        (branch != "decline").then_some("worktree-test")
    );
    assert_eq!(target.exists(), success);
    if success {
        assert_eq!(
            git(&target, &["branch", "--show-current"]),
            expected_target["branch"].as_str().unwrap_or_default()
        );
        if branch == "detached" {
            assert_eq!(
                git(&target, &["rev-parse", "HEAD"]),
                expected_target["commit"]
            );
        }
        let admin = git(&target, &["rev-parse", "--absolute-git-dir"]);
        let meta: Value = serde_json::from_slice(
            &fs::read(Path::new(&admin).join("paseo/worktree.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            meta["worktreeManagerPluginId"],
            json!(persisted.worktree_manager_plugin_id)
        );
    } else if branch == "wrong" {
        assert_eq!(events["remove"]["reason"], "rollback");
    } else if branch == "throw" {
        assert!(
            reply["error"].as_str().unwrap().contains("restore failed"),
            "{reply}"
        );
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_adopts_manager_checkout() {
    check_restore("actual", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_adopts_detached_commit() {
    check_restore("detached", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_falls_back_on_decline_and_clears_manager() {
    check_restore("decline", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_falls_back_on_decline_and_clears_manager() {
    check_restore("decline", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_keeps_archive_on_manager_error_or_invalid_response() {
    check_restore("throw", false).await;
    check_restore("invalid", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_rolls_back_wrong_manager_head() {
    check_restore("wrong", false).await;
}
