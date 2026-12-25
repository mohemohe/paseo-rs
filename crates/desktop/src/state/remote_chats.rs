//! The agents of other hosts on the screen: the open view's, and those that plugins' chats show.

use super::{
    AgentSession, BridgeCommand, ComposerDraftKey, PeerLookup, PendingPermissions, RemoteAgentView,
    State,
};

impl RemoteAgentView {
    pub(crate) fn is(&self, server_id: &str, agent_id: &str) -> bool {
        self.server_id == server_id && self.agent_id == agent_id
    }

    pub(crate) fn key(&self) -> (String, String) {
        (self.server_id.clone(), self.agent_id.clone())
    }
}

impl State {
    pub(crate) fn remote_views(&self) -> impl Iterator<Item = &RemoteAgentView> {
        self.remote_agent.iter().chain(&self.remote_chats)
    }

    pub(super) fn remote_views_mut(&mut self) -> impl Iterator<Item = &mut RemoteAgentView> {
        self.remote_agent.iter_mut().chain(&mut self.remote_chats)
    }

    pub(crate) fn remote_view(&self, server_id: &str, agent_id: &str) -> Option<&RemoteAgentView> {
        self.remote_views()
            .find(|view| view.is(server_id, agent_id))
    }

    pub(crate) fn remote_view_mut(
        &mut self,
        server_id: &str,
        agent_id: &str,
    ) -> Option<&mut RemoteAgentView> {
        self.remote_views_mut()
            .find(|view| view.is(server_id, agent_id))
    }

    /// The agent of a composer, when it is on another host.
    pub(crate) fn remote_view_of(&self, key: &ComposerDraftKey) -> Option<&RemoteAgentView> {
        self.remote_view(key.server_id.as_deref()?, &key.agent_id)
    }

    /// The other host's agent whose composer is in use: that of a plugin's chat, or of the open
    /// view.
    pub(crate) fn active_remote(&self) -> Option<&RemoteAgentView> {
        match self.chat_composer_key() {
            Some(key) => self.remote_view_of(&key),
            None => self.remote_agent.as_ref(),
        }
    }

    /// The composer in use of an agent on another host: that of a plugin's chat, or of its view.
    pub(crate) fn remote_composer_key(&self, server_id: &str, agent_id: &str) -> ComposerDraftKey {
        let key = ComposerDraftKey::remote(server_id, agent_id);
        self.chat_composer_key()
            .filter(|chat| chat.of_agent() == key)
            .unwrap_or(key)
    }

    /// Where text on its way back to `key` goes: its chat may be gone, but not its agent.
    pub(crate) fn shown_composer_key(&self, key: ComposerDraftKey) -> ComposerDraftKey {
        match key.chat {
            Some(chat) if !self.chats.contains(chat) => key.of_agent(),
            _ => key,
        }
    }

    pub(super) fn new_remote_view(&self, server_id: &str, agent_id: &str) -> RemoteAgentView {
        let host_label = self
            .connected_hosts
            .iter()
            .find(|host| host.server_id.as_option().is_some_and(|id| id == server_id))
            .and_then(|host| host.label.as_option().cloned())
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| server_id.to_owned());
        let mut session = AgentSession {
            id: agent_id.to_owned(),
            title: agent_id.to_owned(),
            ..Default::default()
        };
        if let Some((title, provider)) = self
            .schedules
            .hosts
            .get(server_id)
            .and_then(|host| host.agents.as_ref()?.get(agent_id))
        {
            session.title = title.clone();
            session.provider = crate::bridge::provider_label(provider);
        } else if let Some(PeerLookup::Resolved(Some(row))) = self
            .peer_senders
            .borrow()
            .get(&(server_id.to_owned(), agent_id.to_owned()))
        {
            session.title = row.title.clone();
            session.provider = row.provider.clone();
            session.config.cwd = row.cwd.clone();
        }
        // A message may still be on its way from when the agent was last shown.
        let sending = self
            .remote_sends
            .get(&(server_id.to_owned(), agent_id.to_owned()));
        RemoteAgentView {
            server_id: server_id.to_owned(),
            agent_id: agent_id.to_owned(),
            workspace_id: None,
            host_label,
            request_id: 0,
            loading: false,
            pending_before: None,
            error: None,
            session,
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            retention: Default::default(),
            epoch: None,
            retirements: Default::default(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: PendingPermissions::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            sending: sending.is_some(),
            send_request_id: sending.map_or(0, |send| send.request_id),
            send_error: None,
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
        }
    }

    pub(super) fn start_remote_view(&mut self, server_id: &str, agent_id: &str) {
        self.watch_remote_agent(server_id, agent_id);
        self.request_remote_agent(server_id, agent_id, None);
    }

    pub(super) fn watch_remote_agent(&self, server_id: &str, agent_id: &str) {
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::WatchRemoteAgent {
                server_id: server_id.to_owned(),
                agent_id: agent_id.to_owned(),
            });
        }
    }

    /// Hands a view that was closed to the chat that still shows its agent, or lets it go.
    pub(super) fn leave_remote_view(&mut self, view: RemoteAgentView) {
        let key = view.key();
        if self.chats.remote_agents().contains(&key) {
            self.remote_chats.push(view);
            return;
        }
        self.remote_agent_refreshes.remove(&key);
        if let Some(commands) = &self.bridge_commands {
            let (server_id, agent_id) = key;
            let _ = commands.send(BridgeCommand::UnwatchRemoteAgent {
                server_id,
                agent_id,
            });
        }
    }

    /// Follows the agents of other hosts that the chats on the screen show.
    pub(crate) fn sync_remote_chats(&mut self) {
        let shown = self.chats.remote_agents();
        for view in std::mem::take(&mut self.remote_chats) {
            self.leave_remote_view(view);
        }
        for (server_id, agent_id) in shown {
            if self.remote_view(&server_id, &agent_id).is_none() {
                let view = self.new_remote_view(&server_id, &agent_id);
                self.remote_chats.push(view);
                self.start_remote_view(&server_id, &agent_id);
            }
        }
    }
}
