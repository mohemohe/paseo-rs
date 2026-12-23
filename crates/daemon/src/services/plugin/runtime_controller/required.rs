//! Whether every required plugin is up. Launches wait here so they never skip one.
use std::time::Duration;

use tokio::sync::watch;

#[derive(Default)]
struct State {
    restarting: usize,
    /// Why the daemon must stop because of a required plugin.
    failure: Option<String>,
}

#[derive(Clone)]
pub(in crate::services::plugin) struct RequiredPlugins(watch::Sender<State>);

impl Default for RequiredPlugins {
    fn default() -> Self {
        Self(watch::channel(State::default()).0)
    }
}

/// Held while a required plugin restarts, including the report of its failure.
pub(in crate::services::plugin) struct Restart(RequiredPlugins);

impl Drop for Restart {
    fn drop(&mut self) {
        self.0.0.send_modify(|state| state.restarting -= 1);
    }
}

impl RequiredPlugins {
    pub(in crate::services::plugin) fn restarting(&self) -> Restart {
        self.0.send_modify(|state| state.restarting += 1);
        Restart(self.clone())
    }

    /// Only the first failure counts.
    pub(in crate::services::plugin) fn fail(&self, message: String) {
        self.0.send_if_modified(|state| {
            let first = state.failure.is_none();
            state.failure.get_or_insert(message);
            first
        });
    }

    /// Resolves with the reason once a required plugin is gone.
    pub(in crate::services::plugin) async fn failure(&self) -> String {
        self.0
            .subscribe()
            .wait_for(|state| state.failure.is_some())
            .await
            .expect("self keeps the channel open")
            .failure
            .clone()
            .expect("wait_for matched a failure")
    }

    /// Whether [`Self::ready`] has something to wait for or to report.
    pub(in crate::services::plugin) fn pending(&self) -> bool {
        let state = self.0.borrow();
        state.restarting > 0 || state.failure.is_some()
    }

    pub(in crate::services::plugin) async fn ready(&self) -> Result<(), String> {
        let mut state = self.0.subscribe();
        let state = state
            .wait_for(|state| state.restarting == 0)
            .await
            .expect("self keeps the channel open");
        outcome(&state)
    }

    /// [`Self::ready`] for blocking jobs, which may run with or without a Tokio runtime.
    pub(in crate::services::plugin) fn ready_blocking(&self) -> Result<(), String> {
        loop {
            {
                let state = self.0.borrow();
                if state.restarting == 0 {
                    return outcome(&state);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn outcome(state: &State) -> Result<(), String> {
    match state.failure {
        Some(_) => Err("A required plugin failed; daemon is shutting down".into()),
        None => Ok(()),
    }
}

#[tokio::test]
async fn launches_wait_for_required_restarts_and_fail_with_them() {
    let required = RequiredPlugins::default();
    assert_eq!(required.ready().await, Ok(()));

    let restart = required.restarting();
    let blocking = tokio::task::spawn_blocking({
        let required = required.clone();
        move || required.ready_blocking()
    });
    tokio::time::timeout(Duration::from_millis(60), required.ready())
        .await
        .expect_err("a restart is in progress");
    assert!(!blocking.is_finished());
    drop(restart);
    assert_eq!(blocking.await.unwrap(), Ok(()));

    let restart = required.restarting();
    required.fail("first".into());
    required.fail("second".into());
    drop(restart);
    assert_eq!(required.failure().await, "first");
    let error = "A required plugin failed; daemon is shutting down";
    assert_eq!(required.ready().await, Err(error.into()));
    assert_eq!(required.ready_blocking(), Err(error.into()));
}
