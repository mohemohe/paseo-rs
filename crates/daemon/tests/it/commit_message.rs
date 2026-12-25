//! Checkout commits over the websocket transport with a recording, offline generator.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::workspace_rpc::Client;
use paseo_daemon::integrations::{
    ClaudeCliCommitMessageGenerator, CommitMessageError, CommitMessageGenerator,
    CommitMessageRequest,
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
            plugin_registry: None,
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

struct NoClaudeUsage;

impl ClaudeUsageBackend for NoClaudeUsage {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _: &str, _: &str) -> Result<ClaudeHttpResponse, String> {
        Err("offline tests never call the Claude API".to_owned())
    }
}

fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Runs one task on the test's async runtime from a blocking thread. On a
/// single-threaded runtime a blocking async worker prevents the task from
/// completing before the timeout.
fn worker_progressed(handle: &tokio::runtime::Handle) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let task = handle.spawn(async move {
        let _ = tx.send(());
    });
    let progressed = rx.recv_timeout(Duration::from_secs(2)).is_ok();
    task.abort();
    progressed
}

struct SettingsFifo {
    path: PathBuf,
    contents: &'static str,
    /// Number of settings reads served so far.
    reads: Arc<AtomicUsize>,
    /// Starts true and becomes false if any served read failed the probe, so a
    /// later successful read cannot hide an earlier one that blocked the worker.
    all_worker_free: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Set just before the writer thread calls open(2) on the FIFO.
    writer_entering_open: Arc<AtomicBool>,
    /// Set once the writer thread's open(2) call returns.
    writer_open_returned: Arc<AtomicBool>,
    /// Set when the writer's open(2) returned after stop was requested, showing
    /// that the stop released an open blocked on the FIFO.
    writer_released_by_stop: Arc<AtomicBool>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl SettingsFifo {
    fn assert_read_off_worker(&self, message: &str) {
        assert!(
            self.reads.load(Ordering::SeqCst) >= 1,
            "{message}: settings file was never read"
        );
        assert!(self.all_worker_free.load(Ordering::SeqCst), "{message}");
    }

    fn stop(&mut self) {
        use std::io::Write;
        self.stop.store(true, Ordering::SeqCst);
        // Open both ends so a writer blocked in open(2) observes the stop flag.
        // The handle stays open until the writer exits so it cannot block on a
        // later open instead.
        let unblock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .expect("reopen settings FIFO to release writer");
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        // The writer may have swapped in a fresh FIFO right before stopping.
        // Release any reader already blocked in open(2) by opening both ends
        // without blocking and feeding it the settings contents, then replace
        // the FIFO with a regular file so later opens cannot block either.
        // Both handles stay open until the rename so a released reader sees
        // the contents before EOF.
        let mut rescue = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .expect("reopen settings FIFO to release reader");
        let _ = rescue.write_all(self.contents.as_bytes());
        let _ = rescue.flush();
        let final_path = self.path.with_file_name("settings-final.json");
        if fs::write(&final_path, self.contents).is_ok() {
            let _ = fs::rename(&final_path, &self.path);
        }
        drop(rescue);
        drop(unblock);
    }
}

impl Drop for SettingsFifo {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stand in for a `--settings <file>` settings file with a FIFO. The writer
/// only emits the JSON after a task spawned on the test's async runtime has
/// run, so a read that holds the async worker thread times out and fails the
/// assertion instead of passing by accident. It answers every open, so a
/// daemon that reads the settings file more than once keeps working, and it
/// exits when the fixture stops.
fn create_fifo(path: &Path) -> bool {
    Command::new("mkfifo")
        .arg(path)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn settings_fifo(dir: &Path, contents: &'static str) -> SettingsFifo {
    let path = dir.join("settings.json");
    assert!(create_fifo(&path), "mkfifo failed");
    let reads = Arc::new(AtomicUsize::new(0));
    let all_worker_free = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let reads_flag = reads.clone();
    let flag = all_worker_free.clone();
    let stop_flag = stop.clone();
    let entering_open = Arc::new(AtomicBool::new(false));
    let open_returned = Arc::new(AtomicBool::new(false));
    let released_by_stop = Arc::new(AtomicBool::new(false));
    let entering_flag = entering_open.clone();
    let returned_flag = open_returned.clone();
    let released_flag = released_by_stop.clone();
    let handle = tokio::runtime::Handle::current();
    let fifo = path.clone();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let next = fifo.with_file_name("settings-next.json");
        while !stop_flag.load(Ordering::SeqCst) {
            entering_flag.store(true, Ordering::SeqCst);
            // Opening for writing blocks until the daemon opens the read end.
            let Ok(mut file) = fs::OpenOptions::new().write(true).open(&fifo) else {
                returned_flag.store(true, Ordering::SeqCst);
                return;
            };
            returned_flag.store(true, Ordering::SeqCst);
            if stop_flag.load(Ordering::SeqCst) {
                released_flag.store(true, Ordering::SeqCst);
                return;
            }
            reads_flag.fetch_add(1, Ordering::SeqCst);
            let progressed = worker_progressed(&handle);
            if !progressed {
                flag.store(false, Ordering::SeqCst);
            }
            // Always release the reader so a regression fails the assertion
            // rather than hanging the request.
            let _ = file.write_all(contents.as_bytes());
            let _ = file.flush();
            // Replace the FIFO with a fresh inode before closing this writer,
            // so a reader always sees EOF after one copy even when the daemon
            // opens the settings file again for the next read.
            let _ = fs::remove_file(&next);
            if !create_fifo(&next) || fs::rename(&next, &fifo).is_err() {
                return;
            }
        }
    });
    SettingsFifo {
        path,
        contents,
        reads,
        all_worker_free,
        stop,
        writer_entering_open: entering_open,
        writer_open_returned: open_returned,
        writer_released_by_stop: released_by_stop,
        writer: Some(writer),
    }
}

#[tokio::test]
async fn settings_fifo_keeps_failed_worker_probe_after_a_later_read() {
    let dir = tempfile::tempdir().unwrap();
    let contents = r#"{"marker":"probe"}"#;
    let mut fifo = settings_fifo(dir.path(), contents);
    // Read on the runtime thread itself so the probe cannot run and fails.
    assert_eq!(fs::read_to_string(&fifo.path).unwrap(), contents);
    assert!(!fifo.all_worker_free.load(Ordering::SeqCst));
    assert_eq!(fifo.reads.load(Ordering::SeqCst), 1);
    // A later read from a blocking thread succeeds, but must not clear the
    // earlier failure.
    let path = fifo.path.clone();
    let later = tokio::task::spawn_blocking(move || fs::read_to_string(&path).unwrap())
        .await
        .unwrap();
    assert_eq!(later, contents);
    assert_eq!(fifo.reads.load(Ordering::SeqCst), 2);
    assert!(
        !fifo.all_worker_free.load(Ordering::SeqCst),
        "a later successful read hid the earlier blocked read"
    );
    fifo.stop();
}

#[tokio::test]
async fn settings_fifo_stop_while_writer_blocks_in_open_leaves_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let contents = r#"{"marker":"stopped"}"#;
    let fifo = settings_fifo(dir.path(), contents);
    let path = fifo.path.clone();
    let entering_open = fifo.writer_entering_open.clone();
    let open_returned = fifo.writer_open_returned.clone();
    let released_by_stop = fifo.writer_released_by_stop.clone();
    let enter_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !entering_open.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < enter_deadline,
            "settings FIFO writer never reached open(2)"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    // Give the writer time to enter open(2) and block on the reader-less FIFO.
    // Waiting is not proof that open(2) blocks: a stalled thread can also leave
    // open_returned unset. The assert below still rejects an open that returned,
    // so a fast writer cannot pass this test by accident.
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !open_returned.load(Ordering::SeqCst),
        "settings FIFO writer was not blocked in open(2) before stop"
    );
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let stopper = std::thread::spawn(move || {
        let mut fifo = fifo;
        fifo.stop();
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("settings FIFO stop hung with the writer blocked in open(2)");
    stopper.join().unwrap();
    assert!(
        released_by_stop.load(Ordering::SeqCst),
        "settings FIFO writer's blocked open(2) was not released by stop"
    );
    assert!(
        open_returned.load(Ordering::SeqCst),
        "settings FIFO writer's open(2) never returned"
    );
    let metadata = fs::metadata(&path).unwrap();
    assert!(
        metadata.file_type().is_file(),
        "settings FIFO was not replaced with a regular file"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), contents);
}

/// One attempt at stopping the settings FIFO while a reader is blocked in
/// open(2) on it. Returns false when the reader opened the replacement regular
/// file instead, which means stop ran before the reader entered open(2) and so
/// proves nothing about releasing a blocked reader.
fn stop_settings_fifo_with_reader_blocked(
    dir: &Path,
    contents: &'static str,
    delay: Duration,
) -> bool {
    let path = dir.join("settings.json");
    assert!(create_fifo(&path), "mkfifo failed");
    let mut fifo = SettingsFifo {
        path: path.clone(),
        contents,
        reads: Arc::new(AtomicUsize::new(0)),
        all_worker_free: Arc::new(AtomicBool::new(true)),
        stop: Arc::new(AtomicBool::new(false)),
        writer_entering_open: Arc::new(AtomicBool::new(false)),
        writer_open_returned: Arc::new(AtomicBool::new(false)),
        writer_released_by_stop: Arc::new(AtomicBool::new(false)),
        writer: None,
    };
    let reader_path = path.clone();
    let (entering_tx, entering_rx) = std::sync::mpsc::channel();
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        use std::os::unix::fs::FileTypeExt;
        let _ = entering_tx.send(());
        let mut file = fs::File::open(&reader_path).unwrap();
        let is_fifo = file
            .metadata()
            .expect("fstat on opened settings file")
            .file_type()
            .is_fifo();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        let _ = read_tx.send((text, is_fifo));
    });
    // The reader only signals just before open(2), and opening the write end
    // to confirm the block would release it. Give it time to enter open(2) and
    // block on the writer-less FIFO before stopping.
    entering_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reader never reached open(2)");
    std::thread::sleep(delay);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let stopper = std::thread::spawn(move || {
        fifo.stop();
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("settings FIFO stop hung");
    stopper.join().unwrap();
    let (text, is_fifo) = read_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reader stayed blocked after the settings FIFO stopped");
    reader.join().unwrap();
    if !is_fifo {
        // The reader opened the replacement regular file, so stop beat it to
        // the FIFO and this attempt cannot show the reader was blocked.
        return false;
    }
    assert_eq!(text, contents);
    let metadata = fs::metadata(&path).unwrap();
    assert!(
        metadata.file_type().is_file(),
        "settings FIFO was not replaced with a regular file"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    true
}

#[tokio::test]
async fn settings_fifo_stop_releases_reader_blocked_in_open() {
    let contents = r#"{"marker":"rescued"}"#;
    // A reader stalled before open(2) can race stop and open the replacement
    // regular file. Treat that attempt as inconclusive and retry on a fresh
    // FIFO with a longer grace period instead of failing on timing.
    let delays = [
        Duration::from_millis(50),
        Duration::from_millis(150),
        Duration::from_millis(500),
        Duration::from_millis(1500),
        Duration::from_millis(3000),
    ];
    let mut attempts = 0;
    for delay in delays {
        attempts += 1;
        let dir = tempfile::tempdir().unwrap();
        if stop_settings_fifo_with_reader_blocked(dir.path(), contents, delay) {
            return;
        }
    }
    panic!(
        "reader opened the replacement regular file instead of the FIFO in all {attempts} attempts"
    );
}

struct GenerationGate {
    started: PathBuf,
    release: PathBuf,
    /// Written by the fake Claude CLI only after it observed the release file,
    /// proving the probe ran while the CLI was still waiting.
    released: PathBuf,
    /// Written by the fake Claude CLI if it gave up waiting for the release,
    /// so a timed-out wait cannot pass as a working gate.
    timed_out: PathBuf,
    /// Set when a task on the async runtime ran while the fake Claude CLI was
    /// blocked waiting for the release signal, proving the CLI run is off the
    /// async worker thread.
    worker_free: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    controller: Option<std::thread::JoinHandle<()>>,
}

impl GenerationGate {
    fn assert_cli_off_worker(&self, message: &str) {
        assert!(
            self.released.exists(),
            "{message}: fake CLI never observed the release signal"
        );
        assert!(
            !self.timed_out.exists(),
            "{message}: fake CLI timed out waiting for the release signal"
        );
        assert!(self.worker_free.load(Ordering::SeqCst), "{message}");
    }

    fn start(dir: &Path) -> Self {
        let started = dir.join("claude-started");
        let release = dir.join("claude-release");
        let released = dir.join("claude-released");
        let timed_out = dir.join("claude-timed-out");
        let worker_free = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = tokio::runtime::Handle::current();
        let flag = worker_free.clone();
        let stop_flag = stop.clone();
        let started_path = started.clone();
        let release_path = release.clone();
        let controller = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            loop {
                if stop_flag.load(Ordering::SeqCst) {
                    let _ = fs::write(&release_path, "stop");
                    return;
                }
                if started_path.exists() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let progressed = worker_progressed(&handle);
            flag.store(progressed, Ordering::SeqCst);
            // Always release the script so a regression fails the assertion
            // rather than hanging the request.
            let _ = fs::write(&release_path, "release");
        });
        Self {
            started,
            release,
            released,
            timed_out,
            worker_free,
            stop,
            controller: Some(controller),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = fs::write(&self.release, "stop");
        if let Some(controller) = self.controller.take() {
            let _ = controller.join();
        }
    }
}

impl Drop for GenerationGate {
    fn drop(&mut self) {
        self.stop();
    }
}

fn claude_settings_script(copy: &Path, result: &str, gate: &GenerationGate) -> String {
    format!(
        r#"#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "--version" ]; then
    printf '%s\n' '2.1.999 (Claude Code)'
    exit 0
  fi
done
prev=""
settings=""
for arg in "$@"; do
  if [ "$prev" = "--settings" ]; then settings="$arg"; fi
  prev="$arg"
done
: > "{started}"
i=0
while [ ! -e "{release}" ]; do
  i=$((i + 1))
  if [ "$i" -ge 200 ]; then
    : > "{timed_out}"
    exit 3
  fi
  sleep 0.05
done
: > "{released}"
cp "$settings" "{copy}"
printf '%s' '{result}'
"#,
        copy = copy.display(),
        started = gate.started.display(),
        release = gate.release.display(),
        released = gate.released.display(),
        timed_out = gate.timed_out.display(),
    )
}

fn provider_config(script: &Path, settings: &Path, claude_config: &Path) -> Value {
    json!({
        "agents": {
            "providers": {
                "claude": {
                    "command": [
                        script.to_string_lossy(),
                        "--settings",
                        settings.to_string_lossy()
                    ],
                    "env": {"CLAUDE_CONFIG_DIR": claude_config.to_string_lossy()}
                }
            },
            "metadataGeneration": {
                "providers": [{"provider": "claude", "model": "claude-opus-5-5"}]
            }
        }
    })
}

#[tokio::test]
async fn commit_settings_file_read_and_generation_run_off_the_async_worker_thread() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let tools = tempfile::tempdir().unwrap();
        let mut fifo = settings_fifo(tools.path(), r#"{"marker":"commit-settings"}"#);
        let mut gate = GenerationGate::start(tools.path());
        let copy = tools.path().join("merged-settings.json");
        let script = tools.path().join("claude");
        write_script(
            &script,
            &claude_settings_script(
                &copy,
                r#"{"result":"{\"message\":\"Write from settings\"}"}"#,
                &gate,
            ),
        );
        let claude_config = tools.path().join("claude-config");
        fs::create_dir(&claude_config).unwrap();
        let config = provider_config(&script, &fifo.path, &claude_config);
        let fixture = prepare_fixture(Some(&config.to_string()));
        run_commit(
            fixture,
            Arc::new(ClaudeCliCommitMessageGenerator),
            Arc::new(NoClaudeUsage),
            json!({"paths": ["widget.txt"]}),
            Ok("Write from settings"),
        )
        .await;
        fifo.assert_read_off_worker("commit settings read blocked the async worker thread");
        gate.assert_cli_off_worker("commit generation CLI blocked the async worker thread");
        let merged: Value = serde_json::from_str(&fs::read_to_string(&copy).unwrap()).unwrap();
        assert_eq!(merged["marker"], "commit-settings");
        assert_eq!(merged["fastMode"], false);
        fifo.stop();
        gate.stop();
    })
    .await
    .expect("commit settings test timed out");
}

const GH_CREATE: &str = r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$1 $2" in
  "api --hostname") exit 0 ;;
  "repo view")
    echo '{"owner":{"login":"acme"},"name":"widgets","parent":null,"defaultBranchRef":{"name":"main"}}' ;;
  "repo set-default") exit 1 ;;
  "api -X")
    git --git-dir="$dir/origin.git" show-ref --verify --quiet refs/heads/feature
    printf '%s\n' "$@" >> "$dir/argv"
    echo '{"html_url":"https://github.com/acme/widgets/pull/7","number":7}' ;;
  *) exit 1 ;;
esac
"#;

#[tokio::test]
async fn pr_settings_file_read_and_generation_run_off_the_async_worker_thread() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let mut fifo = settings_fifo(dir.path(), r#"{"marker":"pr-settings"}"#);
        let mut gate = GenerationGate::start(dir.path());
        let copy = dir.path().join("merged-settings.json");
        let script = dir.path().join("claude");
        write_script(
            &script,
            &claude_settings_script(
                &copy,
                r#"{"result":"{\"title\":\"Generated title\",\"body\":\"Generated body\"}"}"#,
                &gate,
            ),
        );
        let claude_config = dir.path().join("claude-config");
        fs::create_dir(&claude_config).unwrap();
        let config = provider_config(&script, &fifo.path, &claude_config);
        fs::write(home.join("config.json"), config.to_string()).unwrap();

        git(dir.path(), &["init", "--bare", "-b", "main", "origin.git"]);
        git(dir.path(), &["init", "-b", "main", "repo"]);
        let repo = dir.path().join("repo");
        for (key, value) in [
            ("user.name", "Paseo Test"),
            ("user.email", "paseo@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git(&repo, &["config", key, value]);
        }
        fs::write(repo.join("widget.txt"), "base\n").unwrap();
        git(&repo, &["add", "widget.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        git(&repo, &["switch", "-c", "feature"]);
        fs::write(repo.join("widget.txt"), "feature\n").unwrap();
        git(&repo, &["commit", "-qam", "feature"]);
        git(&repo, &["config", "core.sshCommand", "false"]);
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:acme/widgets.git"],
        );
        git(
            &repo,
            &["remote", "set-url", "--push", "origin", "../origin.git"],
        );

        let gh = dir.path().join("gh");
        write_script(&gh, GH_CREATE);

        let (config, mut integrations) = crate::workspace_rpc::offline(&home);
        integrations.gh_program = gh;
        integrations.commit_message_generator = Arc::new(ClaudeCliCommitMessageGenerator);
        let daemon = start_daemon_with_integrations(config, integrations)
            .await
            .unwrap();
        let mut client = Client::connect(&daemon, None).await;
        let reply = client
            .request(
                json!({"type": "checkout_pr_create_request", "cwd": repo, "baseRef": "main"}),
                "checkout_pr_create_response",
            )
            .await;
        daemon.shutdown().await.unwrap();
        assert_eq!(reply.get("error"), Some(&Value::Null), "{reply}");
        assert_eq!(reply["url"], "https://github.com/acme/widgets/pull/7");
        assert!(reply.get("success").is_none());
        fifo.assert_read_off_worker("PR settings read blocked the async worker thread");
        gate.assert_cli_off_worker("PR generation CLI blocked the async worker thread");
        let merged: Value = serde_json::from_str(&fs::read_to_string(&copy).unwrap()).unwrap();
        assert_eq!(merged["marker"], "pr-settings");
        assert_eq!(merged["fastMode"], false);
        let argv = fs::read_to_string(dir.path().join("argv")).unwrap();
        assert!(argv.contains("title=Generated title"), "{argv}");
        assert!(argv.contains("body=Generated body"), "{argv}");
        fifo.stop();
        gate.stop();
    })
    .await
    .expect("PR settings test timed out");
}
