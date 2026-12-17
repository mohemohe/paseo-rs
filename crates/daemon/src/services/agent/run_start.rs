//! Waiters for the provider run a directly dispatched prompt opens.
//! Mirrors upstream `waitForAgentRunStartWithTimeout` (agent-prompt.ts) and
//! `waitForAgentRunStart` (agent-manager.ts).

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::oneshot;

/// Upstream `AGENT_RUN_START_TIMEOUT_MS`.
pub(super) const AGENT_RUN_START_TIMEOUT: Duration = Duration::from_secs(120);

/// How a pending run start settled.
#[derive(Debug)]
pub(crate) enum RunStartOutcome {
    /// The provider started the turn (or completed it without a start event).
    Started,
    /// An explicit Stop canceled the run before the provider admitted it.
    Canceled,
    /// The provider refused the start.
    Rejected(String),
}

pub(crate) type RunStart = oneshot::Receiver<RunStartOutcome>;

struct RunStartWaiter {
    turn_id: String,
    /// Stop generation captured when a queued dispatch registered: a Stop that
    /// increments the agent's generation cancels this start even before its event.
    stop_generation: Option<u64>,
    sender: oneshot::Sender<RunStartOutcome>,
}

#[derive(Default)]
pub(super) struct RunStartWaiters {
    waiters: VecDeque<RunStartWaiter>,
}

impl RunStartWaiters {
    pub(super) fn register(&mut self, turn_id: String) -> RunStart {
        let (sender, receiver) = oneshot::channel();
        self.waiters.push_back(RunStartWaiter {
            turn_id,
            stop_generation: None,
            sender,
        });
        receiver
    }

    pub(super) fn register_queued(&mut self, turn_id: String, stop_generation: u64) -> RunStart {
        let (sender, receiver) = oneshot::channel();
        self.waiters.push_back(RunStartWaiter {
            turn_id,
            stop_generation: Some(stop_generation),
            sender,
        });
        receiver
    }

    fn position(&self, turn_id: Option<&str>) -> Option<usize> {
        match turn_id {
            Some(id) => self.waiters.iter().position(|waiter| waiter.turn_id == id),
            None => (!self.waiters.is_empty()).then_some(0),
        }
    }

    pub(super) fn started(&mut self, turn_id: Option<&str>) {
        // A start that names its turn owns only that turn's waiter: a different turn's
        // event must not settle a later waiter. An unnamed start belongs to the oldest waiter.
        if let Some(index) = self.position(turn_id)
            && let Some(waiter) = self.waiters.remove(index)
        {
            let _ = waiter.sender.send(RunStartOutcome::Started);
        }
    }

    pub(super) fn completed(&mut self, turn_id: Option<&str>) {
        // A completed turn ran its prompt even when the provider never sent TurnStarted.
        // An unidentified completion belongs to the oldest waiter; a named one must match.
        if let Some(index) = self.position(turn_id)
            && let Some(waiter) = self.waiters.remove(index)
        {
            let _ = waiter.sender.send(RunStartOutcome::Started);
        }
    }

    pub(super) fn rejected(&mut self, turn_id: &str, error: String) {
        // A stale turn's rejection must not reject a newer waiter.
        let Some(index) = self.position(Some(turn_id)) else {
            return;
        };
        if let Some(waiter) = self.waiters.remove(index) {
            let _ = waiter.sender.send(RunStartOutcome::Rejected(error));
        }
    }

    /// An unidentified cancellation settles a queued start only when a Stop reached the
    /// agent since that batch was submitted; a stale cancellation must not cancel a newer run.
    pub(super) fn canceled_by_stop(&mut self, turn_id: Option<&str>, stop_generation: u64) {
        let Some(index) = self.position(turn_id) else {
            return;
        };
        if !self.waiters[index]
            .stop_generation
            .is_some_and(|dispatched| dispatched != stop_generation)
        {
            return;
        }
        if let Some(waiter) = self.waiters.remove(index) {
            let _ = waiter.sender.send(RunStartOutcome::Canceled);
        }
    }

    /// A Stop cancels the run before the provider admits it, settling every pending start.
    #[cfg(test)]
    pub(super) fn cancel_all(&mut self) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.sender.send(RunStartOutcome::Canceled);
        }
    }

    /// A Stop settles only the pending starts the provider reported as cancelled.
    pub(super) fn cancel_turns(&mut self, turn_ids: &[String]) {
        let mut kept = VecDeque::with_capacity(self.waiters.len());
        while let Some(waiter) = self.waiters.pop_front() {
            if turn_ids.iter().any(|turn_id| turn_id == &waiter.turn_id) {
                let _ = waiter.sender.send(RunStartOutcome::Canceled);
            } else {
                kept.push_back(waiter);
            }
        }
        self.waiters = kept;
    }

    pub(super) fn clear(&mut self) {
        self.waiters.clear();
    }

    #[cfg(test)]
    pub(super) fn pending_turns(&self) -> Vec<&str> {
        self.waiters
            .iter()
            .map(|waiter| waiter.turn_id.as_str())
            .collect()
    }

    /// Settles the failed turn's waiter with the provider's reason, then closes the rest.
    pub(super) fn fail(&mut self, turn_id: Option<&str>, error: String) {
        if let Some(id) = turn_id {
            self.rejected(id, error);
        }
        self.clear();
    }
}

pub(super) enum RunStartFailure {
    Canceled,
    Rejected(String),
    TimedOut(String),
}

pub(super) async fn wait_for_run_start_detailed(
    started: RunStart,
    provider: &str,
    agent_id: &str,
    timeout: Duration,
) -> Result<(), RunStartFailure> {
    match tokio::time::timeout(timeout, started).await {
        Ok(Ok(RunStartOutcome::Started)) => Ok(()),
        Ok(Ok(RunStartOutcome::Canceled)) => Err(RunStartFailure::Canceled),
        Ok(Ok(RunStartOutcome::Rejected(error))) => Err(RunStartFailure::Rejected(error)),
        Ok(Err(_)) => Err(RunStartFailure::Rejected(format!(
            "Agent {agent_id} run finished before starting"
        ))),
        Err(_) => Err(RunStartFailure::TimedOut(format!(
            "{provider} run did not start within {} seconds (phase: run start)",
            timeout.as_secs()
        ))),
    }
}

pub(super) async fn wait_for_run_start(
    started: RunStart,
    provider: &str,
    agent_id: &str,
    timeout: Duration,
) -> Result<(), String> {
    wait_for_run_start_detailed(started, provider, agent_id, timeout)
        .await
        .map_err(|failure| match failure {
            RunStartFailure::Canceled => {
                format!("Agent {agent_id} run was canceled before starting")
            }
            RunStartFailure::Rejected(error) | RunStartFailure::TimedOut(error) => error,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn started_with_matching_id_resolves_waiter() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        waiters.started(Some("turn-1"));
        assert_eq!(
            wait_for_run_start(started, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn started_for_another_turn_does_not_resolve_later_waiter() {
        let mut waiters = RunStartWaiters::default();
        let later = waiters.register("turn-2".to_owned());
        waiters.started(Some("turn-1"));
        assert_eq!(waiters.waiters.len(), 1);
        assert_eq!(
            waiters
                .waiters
                .front()
                .map(|waiter| waiter.turn_id.as_str()),
            Some("turn-2")
        );
        waiters.started(Some("turn-2"));
        assert_eq!(
            wait_for_run_start(later, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn started_without_id_resolves_oldest_waiter() {
        let mut waiters = RunStartWaiters::default();
        let first = waiters.register("turn-1".to_owned());
        let _second = waiters.register("turn-2".to_owned());
        waiters.started(None);
        assert_eq!(
            wait_for_run_start(first, "claude", "a1", Duration::from_secs(1)).await,
            Ok(())
        );
        assert_eq!(waiters.waiters.len(), 1);
        assert_eq!(
            waiters
                .waiters
                .front()
                .map(|waiter| waiter.turn_id.as_str()),
            Some("turn-2")
        );
    }

    #[tokio::test]
    async fn rejected_only_matches_waiter_id() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        waiters.rejected("turn-2", "boom".to_owned());
        assert_eq!(waiters.waiters.len(), 1);
        waiters.rejected("turn-1", "boom".to_owned());
        assert_eq!(
            wait_for_run_start(started, "claude", "a1", Duration::from_secs(1)).await,
            Err("boom".to_owned())
        );
    }

    #[tokio::test]
    async fn completed_only_matches_waiter_id() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        waiters.completed(Some("turn-2"));
        assert_eq!(waiters.waiters.len(), 1);
        waiters.completed(Some("turn-1"));
        assert_eq!(
            wait_for_run_start(started, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn completed_without_id_resolves_oldest_waiter() {
        let mut waiters = RunStartWaiters::default();
        let first = waiters.register("turn-1".to_owned());
        let _second = waiters.register("turn-2".to_owned());
        waiters.completed(None);
        assert_eq!(
            wait_for_run_start(first, "claude", "a1", Duration::from_secs(1)).await,
            Ok(())
        );
        assert_eq!(waiters.waiters.len(), 1);
        assert_eq!(
            waiters
                .waiters
                .front()
                .map(|waiter| waiter.turn_id.as_str()),
            Some("turn-2")
        );
    }

    #[tokio::test]
    async fn clear_drops_waiters_before_start() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        waiters.clear();
        assert_eq!(
            wait_for_run_start(started, "claude", "a1", Duration::from_secs(1)).await,
            Err("Agent a1 run finished before starting".to_owned())
        );
    }

    #[tokio::test]
    async fn fail_reports_provider_error_to_matching_waiter_and_closes_rest() {
        let mut waiters = RunStartWaiters::default();
        let failed = waiters.register("turn-1".to_owned());
        let rest = waiters.register("turn-2".to_owned());
        let error = "No conversation found with session ID: session-1".to_owned();
        waiters.fail(Some("turn-1"), error.clone());
        assert_eq!(
            wait_for_run_start(failed, "claude", "a1", Duration::from_secs(1)).await,
            Err(error)
        );
        assert_eq!(
            wait_for_run_start(rest, "claude", "a1", Duration::from_secs(1)).await,
            Err("Agent a1 run finished before starting".to_owned())
        );
    }

    #[tokio::test]
    async fn wait_without_start_times_out() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        assert_eq!(
            wait_for_run_start(started, "claude", "a1", Duration::from_secs(1)).await,
            Err("claude run did not start within 1 seconds (phase: run start)".to_owned())
        );
    }

    #[tokio::test]
    async fn detailed_reports_rejected_start() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        waiters.rejected("turn-1", "boom".to_owned());
        match wait_for_run_start_detailed(started, "claude", "a1", Duration::from_secs(1)).await {
            Err(RunStartFailure::Rejected(error)) => assert_eq!(error, "boom"),
            Err(RunStartFailure::Canceled) => panic!("unexpected cancellation"),
            Err(RunStartFailure::TimedOut(error)) => panic!("unexpected timeout: {error}"),
            Ok(()) => panic!("expected rejection"),
        }
    }

    #[tokio::test]
    async fn detailed_reports_timeout() {
        let mut waiters = RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        match wait_for_run_start_detailed(started, "claude", "a1", Duration::from_secs(1)).await {
            Err(RunStartFailure::TimedOut(error)) => assert_eq!(
                error,
                "claude run did not start within 1 seconds (phase: run start)"
            ),
            Err(RunStartFailure::Rejected(error)) => panic!("unexpected rejection: {error}"),
            Err(RunStartFailure::Canceled) => panic!("unexpected cancellation"),
            Ok(()) => panic!("expected timeout"),
        }
    }

    #[tokio::test]
    async fn canceled_without_id_resolves_oldest_stopped_waiter() {
        let mut waiters = RunStartWaiters::default();
        let first = waiters.register_queued("turn-1".to_owned(), 0);
        let second = waiters.register_queued("turn-2".to_owned(), 1);
        waiters.canceled_by_stop(None, 1);
        match wait_for_run_start_detailed(first, "claude", "a1", Duration::from_secs(1)).await {
            Err(RunStartFailure::Canceled) => {}
            Err(RunStartFailure::Rejected(error)) => panic!("unexpected rejection: {error}"),
            Err(RunStartFailure::TimedOut(error)) => panic!("unexpected timeout: {error}"),
            Ok(()) => panic!("expected cancellation"),
        }
        // A batch submitted after the Stop is not canceled by its stale cancellation.
        waiters.canceled_by_stop(None, 1);
        assert_eq!(
            waiters
                .waiters
                .front()
                .map(|waiter| waiter.turn_id.as_str()),
            Some("turn-2")
        );
        waiters.cancel_all();
        assert_eq!(
            wait_for_run_start(second, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Err("Agent a1 run was canceled before starting".to_owned())
        );
    }

    #[tokio::test]
    async fn stop_cancels_every_pending_start() {
        let mut waiters = RunStartWaiters::default();
        let first = waiters.register("turn-1".to_owned());
        let second = waiters.register("turn-2".to_owned());
        waiters.cancel_all();
        assert!(waiters.waiters.is_empty());
        for started in [first, second] {
            assert_eq!(
                wait_for_run_start(started, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
                Err("Agent a1 run was canceled before starting".to_owned())
            );
        }
    }

    #[tokio::test]
    async fn cancel_turns_settles_only_the_named_starts() {
        let mut waiters = RunStartWaiters::default();
        let first = waiters.register("turn-1".to_owned());
        let second = waiters.register("turn-2".to_owned());
        let third = waiters.register("turn-3".to_owned());
        waiters.cancel_turns(&["turn-2".to_owned()]);
        assert_eq!(waiters.pending_turns(), ["turn-1", "turn-3"]);
        assert_eq!(
            wait_for_run_start(second, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Err("Agent a1 run was canceled before starting".to_owned())
        );
        waiters.started(Some("turn-1"));
        assert_eq!(
            wait_for_run_start(first, "claude", "a1", AGENT_RUN_START_TIMEOUT).await,
            Ok(())
        );
        assert_eq!(waiters.pending_turns(), ["turn-3"]);
        drop(third);
    }
}
