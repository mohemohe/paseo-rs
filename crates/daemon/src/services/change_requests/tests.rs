use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;

const URL: &str = "https://github.com/owner/repo/pull/42";
const GITEA: &str = "https://watch-436.example/owner/repo/pulls/42";
const OTHER: &str = "https://github.com/owner/repo/pull/43";
const TIMEOUT: Duration = Duration::from_secs(5);
type Read = Result<ChangeRequestSnapshotData, String>;

struct Script {
    replies: Mutex<mpsc::UnboundedReceiver<Read>>,
    reads: AtomicUsize,
}

impl ChangeRequestFetcher for Script {
    fn resolve(&self, input: &str) -> BoxFuture<'_, Result<ResolvedChangeRequest, String>> {
        let url = canonical_url(input);
        let forge = if input == GITEA { "gitea" } else { "github" };
        Box::pin(async move {
            Ok(ResolvedChangeRequest {
                forge: forge.into(),
                url: url?,
            })
        })
    }

    fn fetch(&self, _: &ResolvedChangeRequest) -> BoxFuture<'_, Read> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.replies
                .lock()
                .await
                .recv()
                .await
                .expect("script closed")
        })
    }
}

#[derive(Debug, PartialEq)]
struct Message {
    agent: String,
    id: String,
    url: String,
    text: String,
}

struct Sink {
    attempts: mpsc::UnboundedSender<Message>,
    fail_once: Option<&'static str>,
    failures: AtomicUsize,
}

impl ChangeRequestSink for Sink {
    fn withdraw_pending<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }

    fn deliver(
        &self,
        agent: &str,
        id: &str,
        url: &str,
        text: &str,
    ) -> BoxFuture<'_, Result<(), String>> {
        self.attempts
            .send(Message {
                agent: agent.into(),
                id: id.into(),
                url: url.into(),
                text: text.into(),
            })
            .unwrap();
        let fail =
            self.fail_once == Some(agent) && self.failures.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move { if fail { Err("busy".into()) } else { Ok(()) } })
    }
}

struct Harness {
    service: Arc<ChangeRequestWatches>,
    script: Arc<Script>,
    queue: mpsc::UnboundedSender<Read>,
    messages: mpsc::UnboundedReceiver<Message>,
}

impl Harness {
    fn new(home: &TempDir, window_ms: u64, fail_once: Option<&'static str>) -> Self {
        let (queue, replies) = mpsc::unbounded_channel();
        let script = Arc::new(Script {
            replies: Mutex::new(replies),
            reads: AtomicUsize::new(0),
        });
        let (attempts, messages) = mpsc::unbounded_channel();
        let sink = Arc::new(Sink {
            attempts,
            fail_once,
            failures: AtomicUsize::new(0),
        });
        let service = ChangeRequestWatches::new(
            home.path().to_owned(),
            script.clone(),
            sink,
            WatchTiming {
                initial_delay: Duration::from_millis(1),
                poll_interval: Duration::from_millis(2),
                digest_window: Duration::from_millis(window_ms),
                retry_delay: Duration::from_millis(10),
            },
        );
        Self {
            service,
            script,
            queue,
            messages,
        }
    }

    fn send(&self, data: ChangeRequestSnapshotData) {
        self.queue.send(Ok(data)).unwrap();
    }

    // A new read starts only after the preceding result has been committed.
    async fn wait_for_reads(&self, count: usize) {
        timeout(TIMEOUT, async {
            while self.script.reads.load(Ordering::SeqCst) < count {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn message(&mut self) -> Message {
        timeout(TIMEOUT, self.messages.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn disk(&self) -> Value {
        serde_json::from_slice(&std::fs::read(&self.service.file).unwrap()).unwrap()
    }

    async fn wait_terminal(&self) {
        timeout(TIMEOUT, async {
            while self
                .service
                .state
                .lock()
                .await
                .groups
                .get(URL)
                .is_some_and(|g| !g.watchers.is_empty())
            {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }
}

fn comment(id: &str) -> Activity {
    Activity {
        id: id.into(),
        kind: ActivityKind::Comment,
        url: format!("{URL}#{id}"),
        message: None,
    }
}

fn baseline() -> ChangeRequestSnapshotData {
    ChangeRequestSnapshotData {
        snapshot: ChangeRequestStatus {
            state: RequestState::Open,
            head_sha: "abc".into(),
            checks_state: CheckState::Pending,
            checks: Vec::new(),
            review_decision: None,
        },
        activity: vec![comment("old")],
    }
}

fn failed() -> ChangeRequestSnapshotData {
    let mut data = baseline();
    data.snapshot.checks_state = CheckState::Failed;
    data.snapshot.checks.push(Check {
        id: "job".into(),
        state: CheckState::Failed,
        name: "test \"all\"".into(),
        url: Some("https://ci/run".into()),
    });
    data
}

#[tokio::test]
async fn shares_baseline_and_coalesces_exact_events_per_recipient() {
    let home = tempfile::tempdir().unwrap();
    let mut h = Harness::new(&home, 200, None);
    h.send(baseline());
    let alias = format!("{URL}/?x");
    let (a, b) = tokio::join!(
        h.service.subscribe("a", URL, |_| true),
        h.service.subscribe("a", &alias, |_| true)
    );
    let result = a.unwrap();
    assert_eq!(result, b.unwrap());
    assert_eq!(
        result.to_string(),
        format!(
            r#"{{"url":"{URL}","state":"open","headSha":"abc","checksState":"pending","checks":[],"reviewDecision":null,"subscribed":true,"stale":false}}"#
        )
    );
    assert_eq!(h.disk()[0]["watchers"].as_array().unwrap().len(), 1);
    assert!(h.messages.is_empty());
    h.send(failed());
    h.send(failed());
    h.wait_for_reads(4).await;
    let late = h.service.subscribe("b", URL, |_| true).await.unwrap();
    assert_eq!(late["checksState"], "failed");
    assert_eq!(late["checks"][0]["url"], "https://ci/run");
    let mut next = baseline();
    next.snapshot.checks_state = CheckState::Passed;
    next.activity.extend([comment("new"), comment("new")]);
    h.send(next.clone());
    next.snapshot.state = RequestState::Closed;
    h.send(next);
    let first = h.message().await;
    let second = h.message().await;
    let prefix = format!("Paseo change request update for {URL}\n");
    let shared = format!("Checks passed on abc.\nNew comment: {URL}#new\nChange request closed.");
    assert_eq!(first.url, URL);
    assert_eq!(first.agent, "a");
    assert_eq!(
        first.text,
        format!(
            r#"{prefix}Check failed on abc: "test \"all\"" (https://ci/run)
{shared}"#
        )
    );
    assert_eq!(second.text, format!("{prefix}{shared}"));
    assert_eq!(second.agent, "b");
    let id = first
        .id
        .strip_prefix("change-request-digest:")
        .unwrap()
        .strip_suffix(":a")
        .unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok());
    assert_eq!(second.id, format!("change-request-digest:{id}:b"));
    h.service.shutdown().await;
    assert_eq!(h.disk(), json!([]));
    assert!(h.messages.is_empty());
    assert_eq!(h.script.reads.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn paused_gitea_watch_defers_without_recording_failure() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new(&home, 20, None);
    h.send(baseline());
    h.service.subscribe("a", GITEA, |_| true).await.unwrap();
    h.wait_for_reads(2).await;
    // Another poll won admission after the scheduler checked the deadline.
    h.queue
        .send(Err(
            "Gitea rate limit reached for https://watch-436.example.".into(),
        ))
        .unwrap();
    h.wait_for_reads(3).await;
    let result = h.service.subscribe("a", GITEA, |_| true).await.unwrap();
    assert_eq!(result["stale"], false);
    h.service.shutdown().await;
}

#[tokio::test]
async fn rejects_initial_errors_and_terminal_requests_then_recovers_stale_status() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new(&home, 20, None);
    h.queue.send(Err("read failed".into())).unwrap();
    assert_eq!(
        h.service.subscribe("a", URL, |_| true).await.unwrap_err(),
        "read failed"
    );
    let mut closed = baseline();
    closed.snapshot.state = RequestState::Merged;
    h.send(closed);
    let result = h.service.subscribe("a", URL, |_| true).await.unwrap();
    assert_eq!(result["state"], "merged");
    assert_eq!(result["subscribed"], false);
    assert!(h.service.state.lock().await.workers.is_empty());
    h.send(failed());
    h.service.subscribe("a", URL, |_| true).await.unwrap();
    h.queue.send(Err("offline".into())).unwrap();
    h.wait_for_reads(5).await;
    let stale = h.service.subscribe("a", URL, |_| true).await.unwrap();
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["checksState"], "failed");
    let mut review = failed();
    review.snapshot.review_decision = Some("APPROVED".into());
    h.send(review);
    h.wait_for_reads(6).await;
    let fresh = h.service.subscribe("a", URL, |_| true).await.unwrap();
    assert_eq!(fresh["stale"], false);
    assert_eq!(fresh["reviewDecision"], "APPROVED");
    h.service.shutdown().await;
    assert!(h.messages.is_empty());
    assert_eq!(
        h.service.subscribe("a", URL, |_| true).await.unwrap_err(),
        CLOSED
    );
}

#[tokio::test]
async fn partial_handoff_rotates_id_and_retry_runs_during_a_slow_poll() {
    let home = tempfile::tempdir().unwrap();
    let mut h = Harness::new(&home, 20, Some("b"));
    h.send(baseline());
    h.service.subscribe("a", URL, |_| true).await.unwrap();
    h.service.subscribe("b", URL, |_| true).await.unwrap();
    h.send(failed());
    let ok = h.message().await;
    let failed = h.message().await;
    let retry = h.message().await;
    assert_eq!(ok.agent, "a");
    assert_eq!(failed.agent, "b");
    assert_eq!(retry.agent, "b");
    assert_eq!(retry.text, failed.text);
    assert_ne!(failed.id, retry.id);
    h.service.shutdown().await;
    assert!(h.messages.is_empty());
    assert!(h.disk()[0].get("pendingDigest").is_none());
}

#[tokio::test]
async fn withdraws_pending_events_and_archived_agents_across_urls() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new(&home, 60_000, None);
    h.send(baseline());
    h.service.subscribe("a", URL, |_| true).await.unwrap();
    h.service.subscribe("b", URL, |_| true).await.unwrap();
    let mut closed = failed();
    closed.snapshot.state = RequestState::Closed;
    h.send(closed);
    h.wait_terminal().await;
    assert_eq!(h.disk()[0]["watchers"], json!([]));
    h.send(baseline());
    h.service.subscribe("b", OTHER, |_| true).await.unwrap();
    assert_eq!(
        h.service
            .unsubscribe("a", &format!("{URL}/"))
            .await
            .unwrap(),
        json!({"url": URL, "removed": true})
    );
    assert_eq!(
        h.service.unsubscribe("a", URL).await.unwrap()["removed"],
        false
    );
    assert_eq!(
        h.disk()[0]["pendingDigest"]["recipients"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    h.service.remove_agent("b").await;
    assert_eq!(h.disk(), json!([]));
    assert!(h.service.state.lock().await.workers.is_empty());
    h.service.shutdown().await;
    assert!(h.messages.is_empty());
}

#[tokio::test]
async fn shutdown_flushes_and_restore_retries_prunes_and_continues() {
    let home = tempfile::tempdir().unwrap();
    let mut h = Harness::new(&home, 60_000, Some("active"));
    h.send(baseline());
    h.service.subscribe("active", URL, |_| true).await.unwrap();
    let mut update = baseline();
    update.activity.push(comment("later"));
    h.send(update.clone());
    h.wait_for_reads(3).await;
    h.service
        .subscribe("archived", URL, |_| true)
        .await
        .unwrap();
    h.service.shutdown().await;
    let failed = h.message().await;
    let record = &h.disk()[0];
    assert_eq!(record["forge"], "github");
    assert_eq!(record["seenActivity"], json!(["old", "later"]));
    assert!(record["snapshot"].get("activity").is_none());
    assert_eq!(
        record["pendingDigest"]["recipients"][0]["agentId"],
        "active"
    );
    assert_eq!(record["watchers"].as_array().unwrap().len(), 2);

    let mut restored = Harness::new(&home, 60_000, None);
    restored.service.restore(&|id| id == "active").await;
    assert_eq!(restored.message().await, failed);
    let record = &restored.disk()[0];
    assert_eq!(record["watchers"].as_array().unwrap().len(), 1);
    assert!(record.get("pendingDigest").is_none());
    assert_eq!(
        restored
            .service
            .subscribe("active", URL, |_| true)
            .await
            .unwrap()["stale"],
        true
    );
    update.snapshot.state = RequestState::Merged;
    restored.send(update);
    restored.wait_terminal().await;
    restored.service.shutdown().await;
    assert_eq!(
        restored.message().await.text,
        format!("Paseo change request update for {URL}\nChange request merged.")
    );
    assert!(restored.messages.is_empty());
    assert_eq!(restored.disk(), json!([]));
}

#[test]
fn new_commit_repeats_check_transitions_but_never_repeats_seen_activity() {
    let cr = ResolvedChangeRequest {
        forge: "github".into(),
        url: URL.into(),
    };
    let mut group = Group::baseline(&cr, failed());
    group.add("a");
    let mut data = failed();
    data.snapshot.head_sha = "def".into();
    data.snapshot.checks[0].url = None;
    data.activity.push(Activity {
        kind: ActivityKind::Approval,
        message: Some("Approved!".into()),
        ..comment("approval")
    });
    group.update(data, Duration::from_secs(1));
    for head in ["def", "ghi"] {
        let mut passed = baseline();
        passed.snapshot.head_sha = head.into();
        passed.snapshot.checks_state = CheckState::Passed;
        group.update(passed, Duration::from_secs(1));
    }
    assert_eq!(
        group.pending_digest.unwrap().recipients[0].events,
        [
            r#"Check failed on def: "test \"all\"""#,
            "Approved!",
            "Checks passed on def.",
            "Checks passed on ghi."
        ]
    );
}

#[tokio::test]
async fn subscription_checks_activity_before_and_after_initial_read() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new(&home, 60_000, None);
    assert_eq!(
        h.service.subscribe("a", URL, |_| false).await.unwrap_err(),
        "Agent is no longer active"
    );
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let check = active.clone();
    let service = h.service.clone();
    let waiting = tokio::spawn(async move {
        service
            .subscribe("a", URL, move |_| check.load(Ordering::SeqCst))
            .await
    });
    h.wait_for_reads(1).await;
    active.store(false, Ordering::SeqCst);
    h.send(baseline());
    assert_eq!(
        waiting.await.unwrap().unwrap_err(),
        "Agent is no longer active"
    );
    assert!(!h.service.file.exists());
    assert!(h.service.state.lock().await.workers.is_empty());

    h.send(baseline());
    h.service.subscribe("b", URL, |_| true).await.unwrap();
    let checks = AtomicUsize::new(0);
    let result = h
        .service
        .subscribe("a", URL, move |_| {
            checks.fetch_add(1, Ordering::SeqCst) == 0
        })
        .await;
    assert_eq!(result.unwrap_err(), "Agent is no longer active");
    assert_eq!(h.disk()[0]["watchers"].as_array().unwrap().len(), 1);
    h.service.shutdown().await;
}

#[tokio::test]
async fn unsubscribe_cancels_initial_read_and_withdraws_only_that_watchers_events() {
    let home = tempfile::tempdir().unwrap();
    let mut h = Harness::new(&home, 60_000, None);
    let service = h.service.clone();
    let waiting = tokio::spawn(async move { service.subscribe("a", URL, |_| true).await });
    h.wait_for_reads(1).await;
    assert_eq!(
        h.service.unsubscribe("a", URL).await.unwrap()["removed"],
        true
    );
    assert_eq!(
        waiting.await.unwrap().unwrap_err(),
        "Change request observation ended"
    );
    assert!(h.service.state.lock().await.workers.is_empty());

    h.send(baseline());
    h.service.subscribe("a", URL, |_| true).await.unwrap();
    h.service.subscribe("b", URL, |_| true).await.unwrap();
    h.send(failed());
    h.wait_for_reads(4).await;
    assert_eq!(
        h.service.unsubscribe("a", URL).await.unwrap()["removed"],
        true
    );
    assert_eq!(
        h.service.unsubscribe("a", URL).await.unwrap()["removed"],
        false
    );
    h.service.shutdown().await;
    assert_eq!(h.message().await.agent, "b");
    assert!(h.messages.is_empty());
    assert_eq!(h.disk()[0]["watchers"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn restores_a_terminal_digest_without_polling_or_redelivering_to_archived_agents() {
    let home = tempfile::tempdir().unwrap();
    let h = Harness::new(&home, 60_000, None);
    h.send(baseline());
    h.service.subscribe("a", URL, |_| true).await.unwrap();
    h.service.subscribe("b", URL, |_| true).await.unwrap();
    let mut closed = baseline();
    closed.snapshot.state = RequestState::Closed;
    h.send(closed);
    h.wait_terminal().await;
    let id = h.disk()[0]["pendingDigest"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(h); // Simulate a restart without a graceful flush.

    let mut restored = Harness::new(&home, 20, None);
    restored.service.restore(&|agent| agent == "b").await;
    let message = restored.message().await;
    assert_eq!(message.id, format!("change-request-digest:{id}:b"));
    assert_eq!(
        message.text,
        format!("Paseo change request update for {URL}\nChange request closed.")
    );
    assert!(restored.messages.is_empty());
    assert!(restored.service.state.lock().await.workers.is_empty());
    assert_eq!(restored.disk(), json!([]));
    restored.service.shutdown().await;
}

#[test]
fn poll_failures_double_to_the_scaled_cap_and_success_resets() {
    let mut backoff = PollBackoff::default();
    for multiplier in [1, 2, 4, 8, 16, 20, 20] {
        backoff.record(false);
        assert_eq!(
            backoff.delay(Duration::from_millis(5)),
            Duration::from_millis(5 * multiplier)
        );
    }
    assert_eq!(
        backoff.delay(Duration::from_secs(15)),
        Duration::from_secs(300)
    );
    backoff.record(true);
    assert_eq!(
        backoff.delay(Duration::from_millis(5)),
        Duration::from_millis(5)
    );
}
