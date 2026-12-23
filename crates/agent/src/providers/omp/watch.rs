//! Watches a running OMP turn: its usage, how it ends, and whether OMP still answers.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::mpsc;

use super::super::live_turn::StatsReporter;
use super::super::stdio_rpc::JsonlRpcProcess;
use super::{ABORT_TIMEOUT, OmpSharedState, RPC_TIMEOUT, Timing, lock};

const IDLE_RETRY: Duration = Duration::from_millis(10);
/// How often to look whether the user answered a dialog.
const DIALOG_RETRY: Duration = Duration::from_millis(100);

/// How the event loop is to end a turn.
pub(super) enum TurnEnd {
    /// OMP said that the turn ended, and it is idle.
    Idle,
    /// OMP said nothing for too long.
    Silent { aborted: bool },
}

#[derive(Clone)]
pub(super) struct Watcher {
    pub(super) stats: StatsReporter,
    pub(super) timing: Timing,
    rpc: Weak<JsonlRpcProcess>,
    shared: Arc<Mutex<OmpSharedState>>,
    ends: mpsc::UnboundedSender<(String, TurnEnd)>,
}

impl Watcher {
    pub(super) fn new(
        rpc: &Arc<JsonlRpcProcess>,
        shared: &Arc<Mutex<OmpSharedState>>,
        stats: StatsReporter,
        timing: Timing,
    ) -> (Self, mpsc::UnboundedReceiver<(String, TurnEnd)>) {
        let (ends, ends_rx) = mpsc::unbounded_channel();
        let watcher = Self {
            stats,
            timing,
            rpc: Arc::downgrade(rpc),
            shared: shared.clone(),
            ends,
        };
        (watcher, ends_rx)
    }

    /// Watches the running turn, once per turn.
    pub(super) fn watch(&self) {
        let turn_id = {
            let mut st = lock(&self.shared);
            if st.active_turn_id == st.watched {
                return;
            }
            st.watched = st.active_turn_id.clone();
            let Some(turn_id) = st.watched.clone() else {
                return;
            };
            turn_id
        };
        let (shared, turn) = (self.shared.clone(), turn_id.clone());
        self.stats.follow(self.timing.stats, move || {
            let st = lock(&shared);
            st.is_running(&turn).then(|| st.meter.last_reply())
        });
        tokio::spawn(self.clone().end_when_silent(turn_id));
    }

    /// A prompt that no event follows is not a long turn: a model request that returns nothing
    /// never starts one.
    async fn end_when_silent(self, turn_id: String) {
        loop {
            let left = {
                let mut st = lock(&self.shared);
                if !st.is_running(&turn_id) {
                    return;
                }
                if st.awaiting_tools || st.suspended || !st.pending_ui.is_empty() {
                    st.last_activity = Instant::now();
                }
                self.timing
                    .silence
                    .saturating_sub(st.last_activity.elapsed())
            };
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left).await;
        }
        let Some(rpc) = self.rpc.upgrade() else {
            return;
        };
        // OMP still owns the turn, and would refuse the next prompt.
        let abort = rpc.request(json!({ "type": "abort" }), ABORT_TIMEOUT);
        let aborted = abort.await.is_ok();
        let _ = self.ends.send((turn_id, TurnEnd::Silent { aborted }));
        if !aborted {
            rpc.close().await;
        }
    }

    /// Ends the running turn once OMP is idle.
    pub(super) fn end_when_idle(&self) {
        let Some(turn_id) = lock(&self.shared).active_turn_id.clone() else {
            return;
        };
        let watcher = self.clone();
        tokio::spawn(async move {
            loop {
                let asking = {
                    let st = lock(&watcher.shared);
                    if !st.is_running(&turn_id) {
                        return;
                    }
                    !st.pending_ui.is_empty()
                };
                if asking {
                    tokio::time::sleep(DIALOG_RETRY).await;
                    continue;
                }
                let Some(rpc) = watcher.rpc.upgrade() else {
                    return;
                };
                let state = rpc.request(json!({ "type": "get_state" }), RPC_TIMEOUT);
                let idle = state.await.is_ok_and(|state| {
                    state["isStreaming"] != true && state["isCompacting"] != true
                });
                if idle {
                    let _ = watcher.ends.send((turn_id, TurnEnd::Idle));
                    return;
                }
                drop(rpc);
                tokio::time::sleep(IDLE_RETRY).await;
            }
        });
    }
}
