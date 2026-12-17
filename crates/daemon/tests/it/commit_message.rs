//! Checkout commits over the websocket transport with a recording, offline generator.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::workspace_rpc::Client;
use paseo_daemon::integrations::{
    CommitMessageError, CommitMessageGenerator, CommitMessageRequest,
};
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonIntegrations,
    start_daemon_with_integrations,
};
use serde_json::{Value, json};

struct Fake {
    response: Option<&'static str>,
    requests: Mutex<Vec<CommitMessageRequest>>,
}

impl CommitMessageGenerator for Fake {
    fn generate(&self, request: CommitMessageRequest) -> Result<String, CommitMessageError> {
        self.requests.lock().unwrap().push(request);
        self.response
            .map(str::to_owned)
            .ok_or_else(|| CommitMessageError("offline".into()))
    }
}

impl ClaudeUsageBackend for Fake {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude usage request")
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn commit(
    request: Value,
    response: Option<&'static str>,
    expected: Result<&str, &str>,
) -> Vec<CommitMessageRequest> {
    commit_with_home_config(request, response, expected, None).await
}

struct Fixture {
    home: tempfile::TempDir,
    _checkout: tempfile::TempDir,
    repo: PathBuf,
}

fn prepare_fixture(home_config: Option<&str>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    if let Some(config) = home_config {
        fs::write(home.path().join("config.json"), config).unwrap();
    }
    let checkout = tempfile::tempdir().unwrap();
    let repo = checkout.path().canonicalize().unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Paseo Test"),
        ("user.email", "paseo@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(&repo, &["config", key, value]);
    }
    fs::write(
        repo.join("paseo.json"),
        r#"{"metadataGeneration":{"commitMessage":{"instructions":"Use active voice"}}}"#,
    )
    .unwrap();
    fs::write(repo.join("obsolete.txt"), "obsolete content\n").unwrap();
    git(&repo, &["add", "paseo.json", "obsolete.txt"]);
    git(&repo, &["commit", "-qm", "initial"]);
    git(&repo, &["rm", "obsolete.txt"]);
    fs::create_dir(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/widget.txt"), "nested component\n").unwrap();
    fs::write(repo.join("other.txt"), "unrelated change\n").unwrap();
    git(&repo, &["add", "other.txt"]);
    fs::write(repo.join("widget.txt"), "new component\n").unwrap();
    Fixture {
        home,
        _checkout: checkout,
        repo,
    }
}

async fn run_commit(
    fixture: Fixture,
    generator: Arc<dyn CommitMessageGenerator>,
    claude_usage: Arc<dyn ClaudeUsageBackend>,
    mut request: Value,
    expected: Result<&str, &str>,
) -> PathBuf {
    let repo = fixture.repo.clone();
    let home = fixture.home.path();
    let daemon = start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.to_owned(),
            listen: "0".into(),
        },
        DaemonIntegrations {
            network_interfaces: std::sync::Arc::new(
                paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
            ),
            tunnels: Vec::new(),
            gh_program: home.join("nonexistent-gh"),
            ssh_program: home.join("nonexistent-ssh"),
            tea_program: "/nonexistent/paseo-tests/tea".into(),
            glab_program: home.join("nonexistent-glab"),
            git_poll_interval: Duration::from_secs(60),
            claude_usage,
            commit_message_generator: generator,
        },
    )
    .await
    .unwrap();
    let mut client = Client::connect(&daemon, None).await;
    request["type"] = json!("checkout_commit_request");
    request["cwd"] = json!(repo.join("sub"));
    request["addAll"] = json!(true);
    let selected = request.get("paths").cloned();
    let result = client.request(request, "checkout_commit_response").await;
    match expected {
        Ok(message) => {
            assert_eq!(result["success"], true, "{result}");
            assert_eq!(git(&repo, &["log", "-1", "--format=%B"]), message);
            if let Some(paths) = selected {
                let changed = git(&repo, &["diff", "--name-only", "HEAD^", "HEAD"]);
                assert_eq!(json!(changed.lines().collect::<Vec<_>>()), paths);
                assert!(git(&repo, &["diff", "--cached", "--name-only"]).contains("other.txt"));
            }
        }
        Err(message) => {
            assert_eq!(result["success"], false, "{result}");
            assert_eq!(result["error"]["code"], "UNKNOWN");
            assert_eq!(result["error"]["message"], message);
            assert_eq!(git(&repo, &["log", "-1", "--format=%B"]), "initial");
            assert_eq!(
                git(&repo, &["diff", "--cached", "--name-only"]),
                "obsolete.txt\nother.txt"
            );
        }
    }
    daemon.shutdown().await.unwrap();
    repo
}

async fn commit_with_home_config(
    request: Value,
    response: Option<&'static str>,
    expected: Result<&str, &str>,
    home_config: Option<&str>,
) -> Vec<CommitMessageRequest> {
    let fixture = prepare_fixture(home_config);
    let fake = Arc::new(Fake {
        response,
        requests: Mutex::default(),
    });
    let repo = run_commit(fixture, fake.clone(), fake.clone(), request, expected).await;
    let requests = std::mem::take(&mut *fake.requests.lock().unwrap());
    for request in &requests {
        assert_eq!(request.cwd, repo);
    }
    requests
}

struct OffWorkerCheck {
    handle: tokio::runtime::Handle,
    answered: AtomicBool,
}

impl OffWorkerCheck {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            handle: tokio::runtime::Handle::current(),
            answered: AtomicBool::new(false),
        })
    }
}

impl CommitMessageGenerator for OffWorkerCheck {
    fn generate(&self, _request: CommitMessageRequest) -> Result<String, CommitMessageError> {
        // On a single-threaded runtime, blocking an async worker here prevents
        // this spawned task from sending. A dedicated blocking thread leaves the
        // worker free to run it.
        let (tx, rx) = std::sync::mpsc::channel();
        self.handle.spawn(async move {
            let _ = tx.send(());
        });
        if rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            self.answered.store(true, Ordering::SeqCst);
        }
        Ok("Add widget".to_owned())
    }
}

impl ClaudeUsageBackend for OffWorkerCheck {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        panic!("unexpected Claude usage request")
    }
}

#[tokio::test]
async fn omitted_message_generates_from_only_the_selected_changes() {
    let requests = commit(
        json!({"paths":["widget.txt"]}),
        Some("Add widget"),
        Ok("Add widget"),
    )
    .await;
    assert_eq!(requests.len(), 1);
    let prompt = &requests[0].prompt;
    assert!(prompt.contains("Use active voice"), "{prompt}");
    assert!(prompt.contains("Files changed:"), "{prompt}");
    assert!(prompt.contains("widget.txt"), "{prompt}");
    assert!(prompt.contains("+new component"), "{prompt}");
    assert!(!prompt.contains("nested component"), "{prompt}");
    assert!(!prompt.contains("other.txt"), "{prompt}");
    assert!(!prompt.contains("unrelated change"), "{prompt}");
}

#[tokio::test]
async fn blank_message_attempts_generation_and_falls_back_on_error() {
    let requests = commit(json!({"message":"   "}), None, Ok("Update files")).await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].prompt.contains("other.txt"));
    assert!(requests[0].prompt.contains("widget.txt"));
}

#[tokio::test]
async fn invalid_generated_subject_falls_back() {
    let requests = commit(json!({}), Some("   "), Ok("Update files")).await;
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn explicit_message_bypasses_generation() {
    let manual = "Manual".repeat(13);
    let requests = commit(
        json!({"message":format!(" {manual} ")}),
        Some("unused"),
        Ok(&manual),
    )
    .await;
    assert!(requests.is_empty());
}

#[tokio::test]
async fn empty_selection_rejected_before_generation_or_staging() {
    let requests = commit(
        json!({"paths":[]}),
        Some("unused"),
        Err("No files selected to commit"),
    )
    .await;
    assert!(requests.is_empty());
}

#[tokio::test]
async fn staged_deletion_can_be_committed_alone() {
    let requests = commit(
        json!({"paths":["obsolete.txt"]}),
        Some("Remove obsolete"),
        Ok("Remove obsolete"),
    )
    .await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].prompt.contains("-obsolete content"));
}

#[tokio::test]
async fn metadata_generation_instructions_enter_the_prompt() {
    let requests = commit_with_home_config(
        json!({"paths":["widget.txt"]}),
        Some("Add widget"),
        Ok("Add widget"),
        Some(r#"{"agents":{"metadataGeneration":{"instructions":"Use Japanese in commits"}}}"#),
    )
    .await;
    assert_eq!(requests.len(), 1);
    let prompt = &requests[0].prompt;
    let style = prompt.find("Use active voice").unwrap();
    let host = prompt
        .find(
            "Additional host instructions (follow these too, unless the style above says otherwise):\nUse Japanese in commits",
        )
        .unwrap();
    let json_hint = prompt
        .find("Return JSON only with a single field 'message'.")
        .unwrap();
    let files = prompt.find("Files changed:").unwrap();
    assert!(style < host && host < json_hint && json_hint < files);
}

#[tokio::test]
async fn long_generated_body_falls_back() {
    let requests = commit(
        json!({}),
        Some(
            "Subject\n\nThis generated body puts the full commit message over the character limit.",
        ),
        Ok("Update files"),
    )
    .await;
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn generation_runs_off_the_async_worker_thread() {
    let fixture = prepare_fixture(None);
    let generator = OffWorkerCheck::new();
    run_commit(
        fixture,
        generator.clone(),
        generator.clone(),
        json!({"paths": ["widget.txt"]}),
        Ok("Add widget"),
    )
    .await;
    assert!(
        generator.answered.load(Ordering::SeqCst),
        "commit message generation blocked the async worker thread"
    );
}
