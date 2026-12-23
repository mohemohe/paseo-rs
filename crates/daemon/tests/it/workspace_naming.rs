use std::{fs, path::Path, process::Command, time::Duration};

use crate::{
    fake_claude,
    workspace_rpc::{Client, offline},
};
use paseo_daemon::{DaemonHandle, start_daemon_with_integrations};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

const PROMPT: &str = "Fix the search panel";

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn metadata(path: &Path) -> Value {
    let admin = git(path, &["rev-parse", "--absolute-git-dir"]);
    serde_json::from_slice(&fs::read(Path::new(&admin).join("paseo/worktree.json")).unwrap())
        .unwrap()
}

struct Fixture {
    home: TempDir,
    repo: TempDir,
    daemon: DaemonHandle,
    client: Client,
}

impl Fixture {
    async fn new(reply: Option<&str>) -> Option<Self> {
        Self::new_with_metadata(reply, None).await
    }

    async fn new_with_metadata(
        reply: Option<&str>,
        metadata_generation: Option<Value>,
    ) -> Option<Self> {
        let fake = fake_claude::find()
            .map_err(|error| eprintln!("skipping workspace_naming: {error}"))
            .ok()?;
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
                "init",
            ],
        );

        let mut env = json!({"PASEO_FAKE_CLAUDE_RECORD_DIR":home.path().join("record")});
        if let Some(reply) = reply {
            env["PASEO_FAKE_CLAUDE_NAMING_REPLY"] = json!(reply);
        }
        let mut agents = json!({"providers":{"claude":{"command":[fake],"env":env}}});
        if let Some(metadata_generation) = metadata_generation {
            agents["metadataGeneration"] = metadata_generation;
        }
        let config = json!({"agents": agents});
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let (config, integrations) = offline(home.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&integrations.gh_program, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(&integrations.gh_program, fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let daemon = start_daemon_with_integrations(config, integrations)
            .await
            .unwrap();
        let mut client = Client::connect(&daemon, None).await;
        client
            .request(
                json!({"type":"fetch_workspaces_request","subscribe":{}}),
                "fetch_workspaces_response",
            )
            .await;
        Some(Self {
            home,
            repo,
            daemon,
            client,
        })
    }

    async fn create(&mut self, branch: Option<&str>, context: Value) -> Value {
        let mut source = json!({"kind":"worktree","cwd":self.repo.path(),"worktreeSlug":"draft","action":"branch-off","refName":"main"});
        if let Some(branch) = branch {
            source["branchName"] = json!(branch);
        }
        let reply = self
            .client
            .request(
                json!({"type":"workspace.create.request","source":source,
            "firstAgentContext":context}),
                "workspace.create.response",
            )
            .await;
        assert!(reply["workspace"]["id"].is_string(), "{reply}");
        reply["workspace"].clone()
    }

    fn record(&self, id: &Value) -> Value {
        let records: Vec<Value> = serde_json::from_slice(
            &fs::read(self.home.path().join("projects/workspaces.v2.json")).unwrap(),
        )
        .unwrap();
        records
            .into_iter()
            .find(|record| record["workspaceId"] == *id)
            .unwrap()
    }

    fn stdin(&self) -> String {
        fs::read_to_string(self.home.path().join("record/internal/stdin.jsonl")).unwrap_or_default()
    }

    async fn assert_named(&mut self, workspace: &Value, branch: &str) {
        loop {
            let event = self.client.event("workspace_update").await;
            let current = &event["workspace"];
            if current["id"] == workspace["id"] && current["title"] == "Test workspace" {
                assert_eq!(event["kind"], "upsert");
                assert_eq!(
                    current["workspaceDirectory"],
                    workspace["workspaceDirectory"]
                );
                assert_eq!(current["branch"], branch, "{current}");
                break;
            }
        }
        let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
        assert_eq!(git(path, &["branch", "--show-current"]), branch);
        let record = self.record(&workspace["id"]);
        assert_eq!(record["title"], "Test workspace");
        assert_eq!(record["branch"], branch);
    }
}

#[tokio::test]
async fn renames_placeholder_and_publishes_generated_title() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let workspace = f.create(None, json!({"prompt":PROMPT})).await;
    f.assert_named(&workspace, "test-workspace").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    let data = metadata(path);
    assert_eq!(data["version"], 2);
    let marker = &data["firstAgentBranchAutoName"];
    assert_eq!(marker["status"], "attempted");
    assert_eq!(marker["placeholderBranchName"], "draft");
    assert!(marker["attemptedAt"].is_string());
    let input = f.stdin();
    assert!(input.contains("<user-prompt>") && input.contains(PROMPT));
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_branch_keeps_its_name_but_receives_title() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let workspace = f.create(Some("chosen"), json!({"prompt":PROMPT})).await;
    f.assert_named(&workspace, "chosen").await;
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert!(metadata(path).get("firstAgentBranchAutoName").is_none());
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn attachment_only_context_generates_title() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    let workspace = f
        .create(
            None,
            json!({"prompt":"","attachments":[
                {"type":"text","mimeType":"text/plain","text":"Restore keyboard navigation"}
            ]}),
        )
        .await;
    f.assert_named(&workspace, "test-workspace").await;
    let input = f.stdin();
    assert!(input.contains("<attachments>") && input.contains("Restore keyboard navigation"));
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolves_branch_collision() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    git(f.repo.path(), &["branch", "test-workspace"]);
    let workspace = f.create(None, json!({"prompt":PROMPT})).await;
    f.assert_named(&workspace, "test-workspace-2").await;
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_generation_keeps_provisional_state_after_retries() {
    let Some(mut f) = Fixture::new(Some("bad json")).await else {
        return;
    };
    let workspace = f.create(None, json!({"prompt":PROMPT})).await;
    timeout(Duration::from_secs(15), async {
        while f.stdin().matches("Previous response was invalid").count() < 2 {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both retries should reach the fake");
    let path = Path::new(workspace["workspaceDirectory"].as_str().unwrap());
    assert_eq!(
        metadata(path)["firstAgentBranchAutoName"]["status"],
        "attempted"
    );
    assert_eq!(git(path, &["branch", "--show-current"]), "draft");
    let record = f.record(&workspace["id"]);
    assert_eq!(record["title"], PROMPT);
    assert_eq!(record["branch"], "draft");
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_branch_still_applies_title() {
    let Some(mut f) =
        Fixture::new(Some(r#"{"title":"Test workspace","branch":"BAD branch"}"#)).await
    else {
        return;
    };
    let workspace = f.create(None, json!({"prompt":PROMPT})).await;
    f.assert_named(&workspace, "draft").await;
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn metadata_generation_providers_select_claude_model() {
    let Some(mut f) = Fixture::new_with_metadata(
        None,
        Some(json!({"providers":[
            {"provider":"codex","model":"gpt-x"},
            {"provider":"claude","model":"claude-sonnet-4-5"}
        ]})),
    )
    .await
    else {
        return;
    };
    let workspace = f.create(None, json!({"prompt":PROMPT})).await;
    f.assert_named(&workspace, "test-workspace").await;
    let args: Vec<String> =
        serde_json::from_slice(&fs::read(f.home.path().join("record/internal/argv.json")).unwrap())
            .unwrap();
    assert!(
        args.contains(&"--model=claude-sonnet-4-5".to_string()),
        "{args:?}"
    );
    f.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn directory_only_applies_title_and_uses_project_styles() {
    let Some(mut f) = Fixture::new(None).await else {
        return;
    };
    fs::write(
        f.repo.path().join("paseo.json"),
        json!({"metadataGeneration":{
            "title":{"instructions":"Use concise titles"},
            "branchName":{"instructions":"Prefix with dev/"}
        }})
        .to_string(),
    )
    .unwrap();
    let reply = f
        .client
        .request(
            json!({
                "type":"workspace.create.request",
                "source":{"kind":"directory","path":f.repo.path()},
                "firstAgentContext":{"prompt":PROMPT}
            }),
            "workspace.create.response",
        )
        .await;
    let workspace = &reply["workspace"];
    assert!(workspace["id"].is_string(), "{reply}");
    loop {
        let event = f.client.event("workspace_update").await;
        let current = &event["workspace"];
        if current["id"] == workspace["id"] && current["title"] == "Test workspace" {
            break;
        }
    }
    assert_eq!(git(f.repo.path(), &["branch", "--show-current"]), "main");
    let input = f.stdin();
    assert!(input.contains("Use concise titles") && input.contains("Prefix with dev/"));
    assert!(!input.contains("An actionable task label"));
    f.daemon.shutdown().await.unwrap();
}
