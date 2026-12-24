//! What the agent in a terminal is doing, as its hooks report it (upstream
//! `terminal-activity-tracker.ts`).

use paseo_protocol::{
    OptionalNullable, TerminalActivity, TerminalActivityState, TerminalAttentionReason,
    WorkspaceStatus,
};

use crate::router::unix_time_ms;

/// Unknown is not idle: a plain shell, or a terminal whose agent was interrupted, reports nothing.
#[derive(Default)]
pub(super) struct Tracker {
    current: Option<TerminalActivity>,
}

impl Tracker {
    #[cfg(unix)]
    pub(super) fn restored(current: Option<TerminalActivity>) -> Self {
        Self { current }
    }

    pub(super) fn current(&self) -> Option<&TerminalActivity> {
        self.current.as_ref()
    }

    fn reason(&self) -> Option<TerminalAttentionReason> {
        self.current.as_ref()?.attention_reason.as_value().copied()
    }

    fn is_working(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|activity| activity.state == TerminalActivityState::Working)
    }

    /// Each update returns the previous activity when it changed something.
    pub(super) fn report(
        &mut self,
        state: TerminalActivityState,
    ) -> Option<Option<TerminalActivity>> {
        use TerminalActivityState::{Attention, Idle, Working};
        match state {
            Idle if self.is_working() => {
                self.replace(Some((Idle, Some(TerminalAttentionReason::Finished))))
            }
            Idle if self.reason() == Some(TerminalAttentionReason::Finished) => None,
            Idle => self.replace(Some((Idle, None))),
            Working => self.replace(Some((Working, None))),
            Attention => self.replace(Some((Idle, Some(TerminalAttentionReason::NeedsInput)))),
        }
    }

    pub(super) fn clear_attention(&mut self) -> Option<Option<TerminalActivity>> {
        self.reason()?;
        self.replace(Some((TerminalActivityState::Idle, None)))
    }

    /// Ctrl+C or Escape: the agent may stop without a hook telling so.
    pub(super) fn interrupt(&mut self) -> Option<Option<TerminalActivity>> {
        if self.is_working() {
            self.replace(None)
        } else {
            None
        }
    }

    pub(super) fn clear(&mut self) -> Option<Option<TerminalActivity>> {
        self.replace(None)
    }

    fn replace(
        &mut self,
        next: Option<(TerminalActivityState, Option<TerminalAttentionReason>)>,
    ) -> Option<Option<TerminalActivity>> {
        let current = self
            .current
            .as_ref()
            .map(|activity| (activity.state, self.reason()));
        if current == next {
            return None;
        }
        let next = next.map(|(state, reason)| TerminalActivity {
            state,
            attention_reason: reason.map_or(OptionalNullable::Missing, OptionalNullable::Value),
            changed_at: unix_time_ms(),
        });
        Some(std::mem::replace(&mut self.current, next))
    }
}

/// Upstream `deriveTerminalActivityStatusBucket`: what the terminal adds to its workspace's
/// status.
pub(crate) fn status(activity: Option<&TerminalActivity>) -> Option<WorkspaceStatus> {
    let activity = activity?;
    match (activity.attention_reason.as_value(), activity.state) {
        (Some(TerminalAttentionReason::NeedsInput), _) => Some(WorkspaceStatus::NeedsInput),
        (Some(TerminalAttentionReason::Finished), _) => Some(WorkspaceStatus::Attention),
        (None, TerminalActivityState::Working) => Some(WorkspaceStatus::Running),
        (None, TerminalActivityState::Attention) => Some(WorkspaceStatus::NeedsInput),
        (None, TerminalActivityState::Idle) => None,
    }
}

/// One change of a terminal's activity.
#[derive(Clone, Debug)]
pub(crate) struct ActivityChange {
    pub(crate) terminal_id: String,
    pub(crate) name: String,
    pub(crate) cwd: String,
    pub(crate) workspace_id: String,
    pub(crate) activity: Option<TerminalActivity>,
    pub(crate) previous: Option<TerminalActivity>,
}

impl ActivityChange {
    pub(crate) fn changes_status(&self) -> bool {
        status(self.previous.as_ref()) != status(self.activity.as_ref())
    }

    /// Why the user should look at the terminal now.
    pub(crate) fn attention(&self) -> Option<TerminalAttentionReason> {
        self.activity.as_ref()?.attention_reason.as_value().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TerminalActivityState::{Attention, Idle, Working};

    fn reason(tracker: &Tracker) -> Option<TerminalAttentionReason> {
        tracker.reason()
    }

    #[test]
    fn a_finished_turn_asks_for_attention_until_it_is_seen() {
        let mut tracker = Tracker::default();
        assert!(tracker.report(Idle).is_some());
        assert_eq!(status(tracker.current()), None);
        assert_eq!(
            tracker.report(Working).unwrap().unwrap().state,
            TerminalActivityState::Idle
        );
        assert_eq!(status(tracker.current()), Some(WorkspaceStatus::Running));
        assert!(tracker.report(Working).is_none());
        assert!(tracker.report(Idle).is_some());
        assert_eq!(reason(&tracker), Some(TerminalAttentionReason::Finished));
        // Claude reports the end of a turn and of the session.
        assert!(tracker.report(Idle).is_none());
        assert_eq!(status(tracker.current()), Some(WorkspaceStatus::Attention));
        assert!(tracker.clear_attention().is_some());
        assert_eq!(status(tracker.current()), None);
        assert!(tracker.clear_attention().is_none());
    }

    #[test]
    fn waiting_for_input_and_interrupts() {
        let mut tracker = Tracker::default();
        tracker.report(Working);
        tracker.report(Attention);
        assert_eq!(status(tracker.current()), Some(WorkspaceStatus::NeedsInput));
        assert!(tracker.interrupt().is_none());
        tracker.report(Working);
        assert!(tracker.interrupt().is_some());
        assert_eq!(tracker.current(), None);
    }
}
