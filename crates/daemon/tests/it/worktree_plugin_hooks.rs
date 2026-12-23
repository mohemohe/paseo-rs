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
    function pause(stage) {
        events.paused = stage;
        events.attempts = (events.attempts || 0) + 1;
        return new Promise((resolve, reject) => {
            complete = () => resolve(undefined);
            setTimeout(() => reject(new Error("pause timed out")), 10000);
        });
    }
    server.handle(inspect, path => {
        if (path) complete({type:events.restore ? "restored" : "created", path});
        return JSON.stringify(events);
    });
    server.addHook("worktree.create.before", ({request}) => {
        events.before = request;
        switch (request.branch) {
            case "pause-before": return pause("before");
            case "rename": return {...request, branch:"renamed"};
            case "reject": throw new Error("blocked before");
            case "invalid": return {...request, repoRoot:request.path};
        }
    });
    server.addHook("worktree.create.after", event => {
        events.after = event;
        if (event.worktree.branch === "pause-abort") return pause("after").then(() => { throw new Error("blocked after"); });
        if (event.worktree.branch === "pause-after") return pause("after");
        if (event.worktree.branch.endsWith("abort")) throw new Error("blocked after");
    });
    server.registerWorktreeManager({
        create(request) {
            events.create = request;
            if (request.branch === "pause-manager") return pause("manager");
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
                case "deleted":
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
            if (request.branch === "pause-rollback") return pause("rollback");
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

fn init_repo() -> TempDir {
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
    repo
}

async fn setup() -> (TempDir, TempDir, DaemonHandle, Client) {
    let home = tempfile::tempdir().unwrap();
    let repo = init_repo();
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

async fn wait_for_plugin(client: &mut Client, key: &str, value: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = inspect(client, "").await;
            if events[key] == value || events[key]["branch"] == value {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("plugin did not enter the callback")
}

async fn paused_creation(stage: &str) {
    let (_home, repo, daemon, mut control) = setup().await;
    let other = init_repo();
    let launch = |mut client: Client| {
        let request = json!({
            "type":"workspace.create.request", "idempotencyKey":"same-creation",
            "source":{"kind":"worktree","cwd":repo.path(),"worktreeSlug":format!("pause-{stage}"),
                      "action":"branch-off","refName":"main"}
        });
        tokio::spawn(async move { client.request(request, "workspace.create.response").await })
    };
    let first = launch(Client::connect(&daemon, None).await);
    wait_for_plugin(&mut control, "paused", stage).await;
    let retry = launch(Client::connect(&daemon, None).await);
    // This RPC has no creation receipt. It must wait on the checkout itself.
    let mut legacy = Client::connect(&daemon, None).await;
    let cwd = repo.path().to_owned();
    let slug = format!("pause-{stage}");
    let competing = tokio::spawn(async move { create(&mut legacy, &cwd, &slug).await });
    let mut observer = Client::connect(&daemon, None).await;
    let progress = tokio::time::timeout(Duration::from_secs(5), async {
        let listed = observer
            .request(
                json!({"type":"fetch_workspaces_request","subscribe":{}}),
                "fetch_workspaces_response",
            )
            .await;
        assert_eq!(listed["entries"], json!([]));
        create(&mut observer, other.path(), "independent").await
    })
    .await;
    let waiting = !first.is_finished() && !retry.is_finished() && !competing.is_finished();
    inspect(&mut control, "resume").await;
    let independent = progress.expect("unrelated listing or creation stalled");
    assert!(independent["error"].is_null(), "{independent}");
    assert!(waiting, "all callers must wait for the callback");
    let reply = first.await.unwrap();
    let replay = retry.await.unwrap();
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["creation"]["phase"], "completed", "{reply}");
    assert_eq!(reply["creation"], replay["creation"]);
    let conflict = competing.await.unwrap();
    assert!(
        conflict["error"]
            .as_str()
            .unwrap()
            .contains("already exists"),
        "{conflict}"
    );
    assert!(conflict["workspace"].is_null());
    assert_eq!(inspect(&mut control, "").await["attempts"], 1);
    assert_eq!(
        git(repo.path(), &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        2
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_before_hook_allows_unrelated_listing_and_creation() {
    paused_creation("before").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_manager_allows_unrelated_listing_and_creation() {
    paused_creation("manager").await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_hook_directory_adoption_preserves_checkout() {
    check_adoption("pause-after", "already registered").await;
    check_adoption("pause-abort", "worktree.create.after failed: blocked after").await;
}

async fn check_adoption(branch: &'static str, expected_error: &str) {
    let (_home, repo, daemon, mut control) = setup().await;
    let mut client = Client::connect(&daemon, None).await;
    let source = repo.path().to_owned();
    let creating = tokio::spawn(async move { create(&mut client, &source, branch).await });
    let events = wait_for_plugin(&mut control, "paused", "after").await;
    let path = &events["after"]["worktree"]["path"];
    let opened = control
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":path}}),
            "workspace.create.response",
        )
        .await;
    let edit = Path::new(path.as_str().unwrap()).join("local-edit");
    fs::write(&edit, "keep").unwrap();
    inspect(&mut control, "resume").await;
    assert!(opened["error"].is_null(), "{opened}");
    let reply = creating.await.unwrap();
    assert!(
        reply["error"].as_str().unwrap().contains(expected_error),
        "{reply}"
    );
    assert_eq!(
        git(
            Path::new(path.as_str().unwrap()),
            &["branch", "--show-current"]
        ),
        branch
    );
    assert_eq!(fs::read_to_string(edit).unwrap(), "keep");
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_receipt_rolls_back_without_blocking_bootstrap() {
    let (home, repo, daemon, mut control) = setup().await;
    let mut client = Client::connect(&daemon, None).await;
    let target = home.path().canonicalize().unwrap().join("external");
    let request = json!({
        "type":"workspace.create.request", "idempotencyKey":"superseded",
        "source":{"kind":"worktree","cwd":repo.path(),"worktreeSlug":"managed","refName":"main"}
    });
    let create =
        tokio::spawn(async move { client.request(request, "workspace.create.response").await });
    wait_for_plugin(&mut control, "create", "managed").await;
    let receipt = fs::read_dir(home.path().join("creations"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let mut replacement: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    replacement["snapshot"]["revision"] = json!(42);
    fs::write(&receipt, replacement.to_string()).unwrap();
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "-b",
            "pause-rollback",
            target.to_str().unwrap(),
            "main",
        ],
    );
    inspect(&mut control, target.to_str().unwrap()).await;
    let events = wait_for_plugin(&mut control, "paused", "rollback").await;
    assert_eq!(events["remove"]["reason"], "rollback");
    let mut observer = Client::connect(&daemon, None).await;
    let listing = tokio::time::timeout(
        Duration::from_secs(5),
        observer.request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        ),
    )
    .await;
    inspect(&mut control, "resume").await;
    assert_eq!(
        listing.expect("bootstrap stalled during rollback")["entries"],
        json!([])
    );
    let reply = create.await.unwrap();
    assert!(
        reply["error"].as_str().unwrap().contains("receipt changed"),
        "{reply}"
    );
    assert!(reply["workspace"].is_null());
    assert_eq!(
        fs::read_to_string(receipt).unwrap(),
        replacement.to_string()
    );
    assert!(!target.exists());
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
        let events = wait_for_plugin(&mut helper, "create", "managed").await;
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
    if branch == "deleted" {
        git(repo.path(), &["branch", "-D", branch]);
    }
    fs::write(repo.path().join("paseo.json"), "{}").unwrap();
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
                if branch == "detached" {
                    fs::write(target.join("paseo.json"), "{ }").unwrap();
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
    if matches!(branch, "actual" | "detached") {
        assert_eq!(
            fs::read_to_string(target.join("paseo.json")).unwrap(),
            if branch == "actual" { "{}" } else { "{ }" }
        );
    }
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
async fn undo_keeps_archive_when_manager_declines_deleted_branch() {
    check_restore("deleted", true).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_worktree_waits_for_a_restarting_required_plugin() {
    let (home, repo, daemon, mut client) = setup().await;
    let reply = client
        .request(
            json!({"type":"plugin.set_required.request","pluginId":"worktree-test","required":true}),
            "plugin.set_required.response",
        )
        .await;
    assert_eq!(reply["plugin"]["required"], true, "{reply}");
    // Starting takes long enough that the worktree request arrives without a running plugin.
    // The runtime limits the loop turns of each function call, so an inner function does the waiting.
    let slow = SOURCE.replace(
        "    const events = {};",
        "    const events = {}, start = Date.now();\n    const spin = () => { for (let i = 0; i < 10000; i++); };\n    while (Date.now() - start < 1500) spin();",
    );
    fs::write(home.path().join("source/index.server.ts"), slow).unwrap();
    let mut other = Client::connect(&daemon, None).await;
    let reload = tokio::spawn(async move {
        other
            .request(
                json!({"type":"plugin.reload.request","pluginId":"worktree-test"}),
                "plugin.reload.response",
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    let reply = create(&mut client, repo.path(), "rename").await;
    assert!(reply["error"].is_null(), "{reply}");
    let path = Path::new(reply["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(path, &["branch", "--show-current"]), "renamed");
    let reloaded = reload.await.unwrap();
    assert_eq!(reloaded["plugin"]["status"], "running", "{reloaded}");
    daemon.shutdown().await.unwrap();
}
