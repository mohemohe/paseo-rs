//! Waiters for the provider run a directly dispatched prompt opens.
//! Mirrors upstream `waitForAgentRunStartWithTimeout` (agent-prompt.ts) and
//! `waitForAgentRunStart` (agent-manager.ts).

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::oneshot;

/// Upstream `AGENT_RUN_START_TIMEOUT_MS`.
pub(super) const AGENT_RUN_START_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) type RunStart = oneshot::Receiver<Result<(), String>>;

#[derive(Default)]
pub(super) struct RunStartWaiters {
    waiters: VecDeque<(String, oneshot::Sender<Result<(), String>>)>,
}

impl RunStartWaiters {
    pub(super) fn register(&mut self, turn_id: String) -> RunStart {
        let (sender, receiver) = oneshot::channel();
        self.waiters.push_back((turn_id, sender));
        receiver
    }

    pub(super) fn started(&mut self, turn_id: Option<&str>) {
        // A start that names its turn owns only that turn's waiter: a different turn's
        // event must not settle a later waiter. An unnamed start belongs to the oldest waiter.
        let index = match turn_id {
            Some(id) => self.waiters.iter().position(|(waiter, _)| waiter == id),
            None => (!self.waiters.is_empty()).then_some(0),
        };
        if let Some(index) = index
            && let Some((_, sender)) = self.waiters.remove(index)
        {
            let _ = sender.send(Ok(()));
        }
    }

    pub(super) fn completed(&mut self, turn_id: Option<&str>) {
        // A completed turn ran its prompt even when the provider never sent TurnStarted.
        // An unidentified completion belongs to the oldest waiter; a named one must match.
        let index = match turn_id {
            Some(id) => self.waiters.iter().position(|(waiter, _)| waiter == id),
            None => (!self.waiters.is_empty()).then_some(0),
        };
        if let Some(index) = index
            && let Some((_, sender)) = self.waiters.remove(index)
        {
            let _ = sender.send(Ok(()));
        }
    }

    pub(super) fn rejected(&mut self, turn_id: &str, error: String) {
        // A stale turn's rejection must not reject a newer waiter.
        let Some(index) = self.waiters.iter().position(|(id, _)| id == turn_id) else {
            return;
        };
        if let Some((_, sender)) = self.waiters.remove(index) {
            let _ = sender.send(Err(error));
        }
    }

    pub(super) fn clear(&mut self) {
        self.waiters.clear();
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
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(RunStartFailure::Rejected(error)),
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
            waiters.waiters.front().map(|(id, _)| id.as_str()),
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
            waiters.waiters.front().map(|(id, _)| id.as_str()),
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
            waiters.waiters.front().map(|(id, _)| id.as_str()),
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
            Ok(()) => panic!("expected timeout"),
        }
    }
}
