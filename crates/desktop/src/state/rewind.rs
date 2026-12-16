//! Capture the prompt at click time: its retirement may arrive before the RPC reply.

use super::{
    BridgeCommand, ComposerDraftKey, State, TimelineEntry, TimelineKind, VisibleError,
    turn_overlay::TurnOverlay,
};
use crate::i18n::tr;
use paseo_protocol::AgentRewindMode;
use rune::Tx;

const DISCONNECTED: &str = "ホストが接続されていません";

pub(crate) struct PendingRewind {
    pub(crate) mode: AgentRewindMode,
    key: ComposerDraftKey,
    text: String,
}

impl State {
    pub(crate) fn rewind_modes(&self, entry: &TimelineEntry) -> Vec<AgentRewindMode> {
        use AgentRewindMode::*;
        if !self.supports_rewind
            || !self.is_connected()
            || self.child_timeline().is_some()
            || entry.kind != TimelineKind::User
            || entry.message_id.as_deref().is_none_or(str::is_empty)
            || entry.body.trim().is_empty()
        {
            return Vec::new();
        }
        let Some(agent) = self.selected_agent() else {
            return Vec::new();
        };
        if let Some(start) = self
            .timeline_pages
            .get(&agent.id)
            .and_then(|page| page.active_segment_start_seq)
            && entry.position.as_ref().is_some_and(|at| at.seq <= start)
        {
            return Vec::new();
        }
        [
            agent.supports_rewind_conversation.then_some(Conversation),
            agent.supports_rewind_files.then_some(Files),
            agent.supports_rewind_both.then_some(Both),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(crate) fn rewind_prompt(&mut self, id: &str, mode: AgentRewindMode) {
        let Some(agent) = self.selected_agent() else {
            return;
        };
        if self.pending_rewinds.contains_key(&agent.id) {
            return;
        }
        let Some(row) = agent.timeline.iter().find(|row| row.id == id) else {
            return;
        };
        let Some(message_id) = &row.message_id else {
            return;
        };
        if !self.rewind_modes(row).contains(&mode) {
            return;
        }
        let command = BridgeCommand::Rewind {
            agent_id: agent.id.clone(),
            message_id: message_id.clone(),
            mode,
        };
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok())
        {
            self.turn_overlay.dismiss();
            self.rewind_error(tr(self.settings.lang(), DISCONNECTED).to_owned());
            return;
        }
        self.pending_rewinds.insert(
            agent.id.clone(),
            PendingRewind {
                mode,
                key: ComposerDraftKey::new(&self.selected_workspace, &agent.id),
                text: row.body.clone(),
            },
        );
    }

    fn rewind_error(&mut self, message: String) {
        self.visible_error = Some(VisibleError {
            title: tr(self.settings.lang(), "巻き戻しに失敗しました").to_owned(),
            message,
        });
    }

    pub(crate) fn fail_pending_rewinds(&mut self) {
        self.supports_rewind = false;
        if matches!(self.turn_overlay, TurnOverlay::Rewind(_)) {
            self.turn_overlay.dismiss();
        }
        if !self.pending_rewinds.is_empty() {
            self.pending_rewinds.clear();
            self.rewind_error(tr(self.settings.lang(), DISCONNECTED).to_owned());
        }
    }

    pub(crate) fn finish_rewind(
        &mut self,
        agent_id: &str,
        result: Result<(), String>,
        tx: &mut Tx,
    ) {
        let Some(pending) = self.pending_rewinds.remove(agent_id) else {
            return;
        };
        if self.selected_agent == agent_id && matches!(self.turn_overlay, TurnOverlay::Rewind(_)) {
            self.turn_overlay.dismiss();
        }
        if let Err(message) = result {
            self.rewind_error(message);
        } else if pending.mode != AgentRewindMode::Files && self.composer_is_empty(&pending.key) {
            self.set_composer_text(&pending.key, pending.text);
            if self.selected_composer_key().as_ref() == Some(&pending.key) {
                tx.scroll_to_bottom(self.timeline_scroll_key());
                tx.focus(crate::view::COMPOSER_INPUT_KEY, false);
            }
        }
    }
}
