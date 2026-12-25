//! Capture the prompt at click time: its retirement may arrive before the RPC reply.

use super::{
    AgentSession, BridgeCommand, ComposerDraftKey, RemotePendingRewind, State, TimelineEntry,
    TimelineKind, VisibleError, turn_overlay::TurnOverlay,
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
        self.selected_agent()
            .map(|agent| self.rewind_modes_of(agent, entry))
            .unwrap_or_default()
    }

    /// How `agent` can go back to its prompt `entry`.
    pub(crate) fn rewind_modes_of(
        &self,
        agent: &AgentSession,
        entry: &TimelineEntry,
    ) -> Vec<AgentRewindMode> {
        use AgentRewindMode::*;
        if !self.supports_rewind
            || !self.is_connected()
            || entry.kind != TimelineKind::User
            || entry.message_id.as_deref().is_none_or(str::is_empty)
            || entry.body.trim().is_empty()
        {
            return Vec::new();
        }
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

    /// Rewind eligibility for the displayed remote agent: the host advertises `rewind` and
    /// the agent snapshot carries the mode capabilities.
    pub(crate) fn remote_rewind_modes(&self, entry: &TimelineEntry) -> Vec<AgentRewindMode> {
        use AgentRewindMode::*;
        let Some(view) = self.remote_agent.as_ref() else {
            return Vec::new();
        };
        if !view.supports_rewind
            || !self.is_connected()
            || entry.kind != TimelineKind::User
            || entry.message_id.as_deref().is_none_or(str::is_empty)
            || entry.body.trim().is_empty()
        {
            return Vec::new();
        }
        if let Some(start) = view.active_segment_start_seq
            && entry.position.as_ref().is_some_and(|at| at.seq <= start)
        {
            return Vec::new();
        }
        [
            view.session
                .supports_rewind_conversation
                .then_some(Conversation),
            view.session.supports_rewind_files.then_some(Files),
            view.session.supports_rewind_both.then_some(Both),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(crate) fn rewind_remote_prompt(&mut self, id: &str, mode: AgentRewindMode) {
        let Some(view) = self.remote_agent.as_ref() else {
            return;
        };
        if view.pending_rewind.is_some() {
            return;
        }
        let Some(row) = view.session.timeline.iter().find(|row| row.id == id) else {
            return;
        };
        let Some(message_id) = row.message_id.clone() else {
            return;
        };
        if !self.remote_rewind_modes(row).contains(&mode) {
            return;
        }
        let server_id = view.server_id.clone();
        let agent_id = view.agent_id.clone();
        let text = row.body.clone();
        self.next_remote_request = self.next_remote_request.wrapping_add(1);
        let request_id = self.next_remote_request;
        let command = BridgeCommand::RewindRemoteAgent {
            server_id,
            agent_id,
            message_id,
            mode,
            request_id,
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
        if let Some(view) = self.remote_agent.as_mut() {
            view.pending_rewind = Some(RemotePendingRewind {
                request_id,
                mode,
                text,
            });
        }
    }

    pub(crate) fn rewind_prompt(&mut self, id: &str, mode: AgentRewindMode) {
        if let Some(agent) = self.selected_agent() {
            self.rewind_prompt_of(&agent.id.clone(), id, mode);
        }
    }

    pub(crate) fn rewind_prompt_of(&mut self, agent_id: &str, id: &str, mode: AgentRewindMode) {
        let Some(agent) = self.agent_by_id(agent_id) else {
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
        if !self.rewind_modes_of(agent, row).contains(&mode) {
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
                key: self
                    .chat_composer_key()
                    .filter(|key| key.agent_id == agent_id)
                    .or_else(|| crate::composer::provider_switch::agent_key(self, agent_id))
                    .unwrap_or_else(|| ComposerDraftKey::new(&self.selected_workspace, agent_id)),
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

    /// A disconnect or host change ends a pending remote rewind without a reply.
    pub(crate) fn fail_remote_rewind(&mut self) {
        let pending = self
            .remote_agent
            .as_mut()
            .and_then(|view| view.pending_rewind.take());
        if pending.is_some() {
            if matches!(self.turn_overlay, TurnOverlay::Rewind(_)) {
                self.turn_overlay.dismiss();
            }
            self.rewind_error(tr(self.settings.lang(), DISCONNECTED).to_owned());
        }
    }

    /// Applies the host's answer to a remote rewind, restoring the prompt into an empty remote
    /// composer for conversation-mutating modes. The live subscription's rewind event updates
    /// the timeline; a host without it gets a page read instead.
    pub(crate) fn apply_remote_rewind_finished(
        &mut self,
        server_id: &str,
        agent_id: &str,
        request_id: u64,
        result: Result<(), String>,
        tx: &mut Tx,
    ) {
        let Some((mode, text)) = ({
            let Some(view) = self.remote_agent.as_mut() else {
                return;
            };
            if view.server_id != server_id || view.agent_id != agent_id {
                return;
            }
            if view
                .pending_rewind
                .as_ref()
                .is_none_or(|pending| pending.request_id != request_id)
            {
                return;
            }
            view.pending_rewind
                .take()
                .map(|pending| (pending.mode, pending.text))
        }) else {
            return;
        };
        if matches!(self.turn_overlay, TurnOverlay::Rewind(_)) {
            self.turn_overlay.dismiss();
        }
        if let Err(message) = result {
            self.rewind_error(message);
            return;
        }
        let key = ComposerDraftKey::remote(server_id, agent_id);
        if mode != AgentRewindMode::Files && self.composer_text(&key).is_empty() {
            self.set_composer_text(&key, text);
            tx.scroll_to_bottom("remote-agent-timeline-scroll");
            let input_key = self.composer_input_key(&key);
            tx.focus(&input_key, false);
        }
        let mut refresh = None;
        {
            let Some(view) = self.remote_agent.as_mut() else {
                return;
            };
            if mode != AgentRewindMode::Files {
                if !view.live {
                    refresh = Some(false);
                } else if !view.rewind_applies_live {
                    refresh = Some(true);
                }
            }
        }
        match refresh {
            Some(false) => self.refresh_remote_agent(),
            Some(true) => self.request_remote_agent(None),
            None => {}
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
        let chat = pending.key.chat.is_some();
        if (chat || self.selected_agent == agent_id)
            && matches!(self.turn_overlay, TurnOverlay::Rewind(_))
        {
            self.turn_overlay.dismiss();
        }
        if let Err(message) = result {
            self.rewind_error(message);
        } else if pending.mode != AgentRewindMode::Files && self.composer_is_empty(&pending.key) {
            self.set_composer_text(&pending.key, pending.text);
            if self.selected_composer_key().as_ref() == Some(&pending.key) {
                tx.scroll_to_bottom(self.composer_scroll_key());
                let input_key = self.composer_input_key(&pending.key);
                tx.focus(&input_key, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ConnectionStatus, TimelineEntry};
    use rune::{Env, Runtime};
    use std::sync::mpsc::channel;

    fn remote_rewind_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
        let (commands, received) = channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(commands),
            connection: ConnectionStatus::Connected {
                endpoint: "test".into(),
            },
            ..Default::default()
        };
        state.open_remote_agent("remote", "agent-review");
        seed_remote_prompt(&mut state);
        received.try_iter().for_each(drop);
        (state, received)
    }

    fn seed_remote_prompt(state: &mut State) {
        let view = state.remote_agent.as_mut().expect("remote view");
        view.session.id = "agent-review".into();
        view.session.supports_rewind_conversation = true;
        view.supports_rewind = true;
        view.session.timeline = vec![TimelineEntry {
            id: "prompt-1".into(),
            kind: TimelineKind::User,
            message_id: Some("message-1".into()),
            body: "Rewind me".into(),
            ..Default::default()
        }];
    }

    fn rewind_request_id(received: &std::sync::mpsc::Receiver<BridgeCommand>) -> u64 {
        received
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::RewindRemoteAgent { request_id, .. } => Some(request_id),
                _ => None,
            })
            .expect("a remote rewind request")
    }

    #[test]
    fn stale_remote_rewind_reply_does_not_consume_the_next_request() {
        let (state, received) = remote_rewind_state();
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.update(|state, _| {
            state.rewind_remote_prompt("prompt-1", AgentRewindMode::Conversation);
        });
        let first = rewind_request_id(&received);
        rt.update(|state, _| {
            state.close_remote_agent();
            state.open_remote_agent("remote", "agent-review");
            seed_remote_prompt(state);
            state.rewind_remote_prompt("prompt-1", AgentRewindMode::Conversation);
        });
        let second = rewind_request_id(&received);
        assert_ne!(first, second);

        // The first request's slow reply arrives after the view was reopened and rewound again.
        rt.update(|state, tx| {
            state.apply_remote_rewind_finished("remote", "agent-review", first, Ok(()), tx);
        });
        let key = ComposerDraftKey::remote("remote", "agent-review");
        assert!(
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_rewind
                .is_some()
        );
        assert!(rt.state.composer_text(&key).is_empty());

        rt.update(|state, tx| {
            state.apply_remote_rewind_finished("remote", "agent-review", second, Ok(()), tx);
        });
        assert!(
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_rewind
                .is_none()
        );
        assert_eq!(rt.state.composer_text(&key), "Rewind me");
    }
}
