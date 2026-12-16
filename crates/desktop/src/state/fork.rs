//! A fork captures the source setup when selected, even if selection or settings
//! change while the host curates the conversation.

use super::{AgentConfig, BridgeCommand, State, VisibleError};
use crate::composer;
use crate::i18n::tr;
use crate::timeline::{self, StreamItem};
use paseo_protocol::TextAttachment;

pub(crate) const FORK_FAILED: &str = "チャットのフォークに失敗しました";
const MISSING_WORKSPACE: &str = "このエージェントはワークスペース内にありません。";
const DISCONNECTED: &str = "ホストが接続されていません";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForkTarget {
    Tab,
    Workspace,
}

pub(crate) struct PendingFork {
    pub(crate) target: ForkTarget,
    request_id: String,
    workspace_id: String,
    config: AgentConfig,
}

pub(crate) fn fork_turn(state: &mut State, key: &str, target: ForkTarget) {
    if state.pending_fork.is_some() {
        return;
    }
    let Some(agent) = state.selected_agent() else {
        state.fork_error(tr(state.settings.lang(), MISSING_WORKSPACE));
        return;
    };
    // Resolve the clicked footer again so a stale menu can't fork a different turn.
    let boundary = timeline::present(&agent.timeline, agent.turn_running())
        .into_iter()
        .find_map(|item| match item {
            StreamItem::Footer(footer)
                if footer.key == key
                    && (footer.boundary_cursor.is_some()
                        || footer.boundary_message_id.is_some()) =>
            {
                Some((footer.boundary_cursor, footer.boundary_message_id))
            }
            StreamItem::Running { key: running, .. } if running == key => Some((None, None)),
            _ => None,
        });
    let Some((boundary_cursor, boundary_message_id)) = boundary else {
        state.fork_error(FORK_FAILED);
        return;
    };
    let request_id = paseo_client::new_request_id();
    let command = BridgeCommand::ForkContext {
        request_id: request_id.clone(),
        agent_id: agent.id.clone(),
        boundary_cursor,
        boundary_message_id,
    };
    if !state.is_connected()
        || !state
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok())
    {
        state.fork_error(tr(state.settings.lang(), DISCONNECTED));
        return;
    }
    state.pending_fork = Some(PendingFork {
        target,
        request_id,
        workspace_id: state.selected_workspace.clone(),
        config: agent.config.clone(),
    });
}

impl State {
    fn fork_error(&mut self, message: &str) {
        self.turn_overlay.dismiss();
        self.visible_error = Some(VisibleError {
            title: tr(self.settings.lang(), FORK_FAILED).to_owned(),
            message: if message == FORK_FAILED {
                String::new()
            } else {
                message.to_owned()
            },
        });
    }

    pub(crate) fn fail_pending_fork(&mut self) {
        if self.pending_fork.take().is_some() {
            self.fork_error(tr(self.settings.lang(), DISCONNECTED));
        }
    }

    pub(crate) fn finish_fork(
        &mut self,
        request_id: &str,
        result: Result<Box<TextAttachment>, String>,
    ) {
        let Some(fork) = self
            .pending_fork
            .take_if(|fork| fork.request_id == request_id)
        else {
            return;
        };
        self.turn_overlay.dismiss();
        match result {
            Err(error) => self.fork_error(&error),
            Ok(_) if !self.workspaces.iter().any(|ws| ws.id == fork.workspace_id) => {
                self.fork_error(tr(self.settings.lang(), MISSING_WORKSPACE))
            }
            Ok(attachment) => composer::open_fork_draft(
                self,
                &fork.workspace_id,
                fork.config,
                *attachment,
                fork.target == ForkTarget::Workspace,
            ),
        }
    }
}
