//! Upstream delivery.ts "collecting". Only new admissions open a window.
//! A restored queue, a retry and a provider refresh never restart its clock.
use super::*;
use std::time::Duration;
use tokio::time::Instant;

pub(super) struct PeerWindows {
    quiet: Duration,
    maximum: Duration,
    active: HashMap<String, Window>,
    /// The messages of each recipient that the user sent on with "Send now". They may replace a
    /// turn that they cannot join, whoever wrote them.
    sent_now: HashMap<String, HashSet<Utf16Text>>,
    closed: bool,
}

struct Window {
    cap: Instant,
    deadline: watch::Sender<Instant>,
    arrivals: Vec<(i64, Instant)>,
}

impl Default for PeerWindows {
    fn default() -> Self {
        Self {
            quiet: Duration::from_secs(2),
            maximum: Duration::from_secs(10),
            active: HashMap::new(),
            sent_now: HashMap::new(),
            closed: false,
        }
    }
}

fn collects(row: &PersistedQueuedMessage) -> bool {
    row.source.as_ref().is_some_and(|source| {
        row.urgency.is_none()
            || (source.lossy_value()["kind"] == "agent-notification"
                && row.urgency == Some(QueuedMessageUrgency::Steer))
    })
}

impl PeerWindows {
    pub(super) fn admit(&mut self, row: &PersistedQueuedMessage) {
        if self.closed || row.held {
            return;
        }
        let id = &row.recipient_id;
        if !collects(row) {
            self.cancel(id);
            return;
        }
        let now = Instant::now();
        let window = self.active.entry(id.clone()).or_insert_with(|| Window {
            cap: now + self.maximum,
            deadline: watch::channel(now + self.maximum).0,
            arrivals: Vec::new(),
        });
        // A ready timer may still be waiting for the actor. Don't push it back.
        if now < *window.deadline.borrow() {
            let deadline = (now + self.quiet).min(window.cap);
            window.arrivals.push((row.seq, deadline));
            window.deadline.send_replace(deadline);
        }
    }

    pub(super) fn withdraw(&mut self, id: &str, seq: i64) {
        if let Some(window) = self.active.get_mut(id) {
            window.arrivals.retain(|(s, _)| *s != seq);
            if let Some((_, deadline)) = window.arrivals.last() {
                window.deadline.send_replace(*deadline);
            } else {
                self.cancel(id);
            }
        }
    }

    /// `queued` is everything the recipient still has. Other messages were withdrawn.
    pub(super) fn send_now(
        &mut self,
        id: &str,
        rows: &[PersistedQueuedMessage],
        queued: &[PersistedQueuedMessage],
    ) {
        let sent = self.sent_now.entry(id.to_owned()).or_default();
        sent.retain(|message| queued.iter().any(|row| row.id == *message));
        sent.extend(rows.iter().map(|row| row.id.clone()));
    }

    /// Whether the user sent one of the messages on. The next dispatch does not ask again.
    pub(super) fn take_sent_now(&mut self, id: &str, messages: &[Utf16Text]) -> bool {
        let Some(sent) = self.sent_now.get_mut(id) else {
            return false;
        };
        let known = sent.len();
        sent.retain(|message| !messages.contains(message));
        let taken = sent.len() < known;
        if sent.is_empty() {
            self.sent_now.remove(id);
        }
        taken
    }

    pub(super) fn cancel(&mut self, id: &str) {
        self.active.remove(id);
    }

    /// Whether the recipient's rows may dispatch now. Releases a window that
    /// has reached its deadline so a later poll cannot fire it again.
    fn ready(
        &mut self,
        id: &str,
        rows: &[PersistedQueuedMessage],
        running: bool,
        now: Instant,
    ) -> bool {
        if self.closed {
            return false;
        }
        let Some(window) = self.active.get(id) else {
            return true;
        };
        // A peer arriving behind a waiting human must not delay turn-end
        // delivery. A promoted row also bypasses notification batching.
        let immediate = rows.iter().any(|row| {
            !row.held
                && row.state == QueuedMessageState::Queued
                && ((!running && row.source.is_none())
                    || (row.urgency.is_some()
                        && !window.arrivals.iter().any(|(seq, _)| *seq == row.seq)))
        });
        if !immediate && now < *window.deadline.borrow() {
            return false;
        }
        self.cancel(id);
        true
    }
}

impl AgentService {
    pub(crate) async fn set_peer_window(&self, quiet: Duration, maximum: Duration) {
        let mut state = self.inner.state.lock().await;
        state.peer_windows.quiet = quiet;
        state.peer_windows.maximum = maximum;
    }

    pub(crate) async fn close_peer_windows(&self) {
        let mut state = self.inner.state.lock().await;
        state.peer_windows.closed = true;
        state.peer_windows.active.clear();
    }
}

// Polled by the recipient actor alongside commands and provider events. The
// ordinary FlushQueue hand-off wakes an idle actor on the first admission.
// Dropping the window cancels the sleep, and no timer keeps a session alive.
pub(super) async fn elapsed(inner: &Weak<AgentServiceInner>, id: &str) {
    let timer = if let Some(inner) = inner.upgrade() {
        let state = inner.state.lock().await;
        state
            .peer_windows
            .active
            .get(id)
            .map(|w| w.deadline.subscribe())
    } else {
        None
    };
    if let Some(mut timer) = timer {
        loop {
            let deadline = *timer.borrow_and_update();
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return,
                changed = timer.changed() => if changed.is_err() { break; },
            }
        }
    }
    std::future::pending().await
}

pub(super) async fn ready_rows(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    running: bool,
) -> Result<Vec<PersistedQueuedMessage>, String> {
    // Read the rows and clock as one snapshot, including on turn end. Release
    // the partition before preparing attachments or doing any provider I/O.
    let partition = inner.queue_sync.partition(id);
    let _guard = partition.lock().await;
    let rows = list_agent_queue(inner.clone(), id).await?;
    {
        let mut state = inner.state.lock().await;
        if !state.peer_windows.ready(id, &rows, running, Instant::now()) {
            return Ok(Vec::new());
        }
    }
    // A deleted or archived recipient cannot be brought back by a wakeup.
    if lookup_agent_record(inner, id)
        .await?
        .is_none_or(|r| r.archived_at.as_option().is_some())
    {
        return Ok(Vec::new());
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_steers_collect_but_interrupts_and_peer_steers_release_only_their_recipient() {
        let mut windows = PeerWindows::default();
        let mut row: PersistedQueuedMessage = serde_json::from_value(json!({
            "id":"a", "recipientId":"one", "seq":1, "enqueuedAt":"2026-01-01T00:00:00Z",
            "text":"finished", "attachments":[], "unarchive":false, "clearPendingPermissions":false,
            "source":{"kind":"agent-notification","agentId":"child","event":"finished"},
            "urgency":"steer", "held":false, "state":"queued"
        }))
        .unwrap();
        windows.admit(&row);
        row.recipient_id = "two".into();
        windows.admit(&row);
        assert_eq!(windows.active.len(), 2);
        row.urgency = Some(QueuedMessageUrgency::Interrupt);
        windows.admit(&row);
        assert!(!windows.active.contains_key("two"));
        assert!(windows.active.contains_key("one"));
        row.recipient_id = "one".into();
        row.source = Some(LosslessJson::from_value(
            json!({"kind":"agent-message","agentId":"peer"}),
        ));
        row.urgency = Some(QueuedMessageUrgency::Steer);
        windows.admit(&row);
        assert!(windows.active.is_empty());
    }

    #[test]
    fn expired_window_is_released_once_its_rows_are_ready() {
        let mut windows = PeerWindows::default();
        let row: PersistedQueuedMessage = serde_json::from_value(json!({
            "id":"a", "recipientId":"one", "seq":1, "enqueuedAt":"2026-01-01T00:00:00Z",
            "text":"finished", "attachments":[], "unarchive":false, "clearPendingPermissions":false,
            "source":{"kind":"agent-notification","agentId":"child","event":"finished"},
            "held":false, "state":"queued"
        }))
        .unwrap();
        windows.admit(&row);
        let window = windows.active.get("one").expect("admitted window");
        window
            .deadline
            .send_replace(Instant::now() - Duration::from_secs(1));
        let rows = vec![row];
        assert!(windows.ready("one", &rows, true, Instant::now()));
        assert!(
            !windows.active.contains_key("one"),
            "a window that released its rows must not be polled for expiry again"
        );
        assert!(windows.ready("one", &rows, true, Instant::now()));
    }
}
