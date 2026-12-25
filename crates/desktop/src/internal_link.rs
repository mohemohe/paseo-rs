use crate::state::{
    HistoryState, Page, PeerLookup, State, displayed_host, host_id, select_agent, select_host,
};

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct AgentLink {
    pub server_id: String,
    pub agent_id: String,
}

fn decode_id(raw: &str) -> Option<String> {
    let mut bytes = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    let id = std::str::from_utf8(&decoded).ok()?.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

pub fn parse_agent_link(url: &str) -> Option<AgentLink> {
    let url = url.trim();
    let url = url.strip_suffix('#').unwrap_or(url);
    let url = url.strip_suffix('?').unwrap_or(url);
    let (scheme, rest) = url.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    if !scheme.eq_ignore_ascii_case("paseo")
        || !host.eq_ignore_ascii_case("h")
        || path.contains(['?', '#'])
    {
        return None;
    }
    // Empty segments count when resolving "..", even though routing ignores them.
    let mut normalized = Vec::new();
    for segment in path.split('/') {
        if segment == "." || segment.eq_ignore_ascii_case("%2e") {
            continue;
        }
        if segment == ".."
            || segment.eq_ignore_ascii_case(".%2e")
            || segment.eq_ignore_ascii_case("%2e.")
            || segment.eq_ignore_ascii_case("%2e%2e")
        {
            normalized.pop();
        } else {
            normalized.push(segment);
        }
    }
    let mut segments = normalized.into_iter().filter(|s| !s.is_empty());
    let server_id = decode_id(segments.next()?)?;
    if segments.next()? != "agent" {
        return None;
    }
    let agent_id = decode_id(segments.next()?)?;
    segments.next().is_none().then_some(AgentLink {
        server_id,
        agent_id,
    })
}

pub(crate) fn resolve(state: &mut State) {
    let Some((link, server)) = state.pending_agent_link.as_ref().zip(displayed_host(state)) else {
        return;
    };
    if link.server_id != server {
        let is_manager = host_id(state) == Some(link.server_id.as_str());
        let connected = state.connected_hosts.iter().find(|host| {
            host.server_id
                .as_option()
                .is_some_and(|id| id == &link.server_id)
        });
        let online = connected
            .is_some_and(|host| host.enabled && host.status == paseo_protocol::HostStatus::Online);
        let known = connected.is_some();
        let AgentLink {
            server_id,
            agent_id,
        } = link.clone();
        // Unsaved changes would be lost with the tabs of the host shown.
        let unsaved = (is_manager || online) && state.publish_unsaved() > 0;
        if (is_manager || online) && !unsaved {
            // Switch to the agent's host; the workspace is selected once its directory arrives.
            state.page = Page::Workspace;
            select_host(state, &server_id);
            return;
        }
        if known || unsaved {
            // A host that is offline, or cannot be shown now, falls back to the remote agent view.
            state.pending_agent_link = None;
            state.page = Page::Workspace;
            state.open_remote_agent(&server_id, &agent_id);
            return;
        }
        // A cold launch can deliver ServerInfo before the first host directory.
        if !state.connected_hosts_loaded && state.manager_supports("connectedHosts") {
            return;
        }
        state.pending_agent_link = None;
        let message = crate::i18n::tr(state.settings.lang(), "ホストが接続されていません");
        crate::sidebar_archive::toast(state, message);
        return;
    }
    if !state.directory_loaded || state.saved_directory.is_some() {
        return;
    }
    if let Some(workspace) = state
        .workspaces
        .iter()
        .find(|w| w.agents.iter().any(|a| a.id == link.agent_id))
    {
        let workspace = workspace.id.clone();
        let agent = link.agent_id.clone();
        state.pending_agent_link = None;
        state.page = Page::Workspace;
        select_agent(state, &workspace, &agent);
        return;
    }
    // A remote agent that is missing locally keeps the dedicated remote agent view.
    if host_id(state) != Some(link.server_id.as_str()) {
        let server_id = link.server_id.clone();
        let agent_id = link.agent_id.clone();
        state.pending_agent_link = None;
        state.page = Page::Workspace;
        state.open_remote_agent(&server_id, &agent_id);
        return;
    }
    let message = match history_target(state, link) {
        PeerLookup::Pending => return,
        PeerLookup::Resolved(Some(row)) if row.archived => {
            state.pending_agent_link = None;
            open_archived(state, &row);
            return;
        }
        _ => "エージェントを開けませんでした",
    };
    state.pending_agent_link = None;
    crate::sidebar_archive::toast(state, crate::i18n::tr(state.settings.lang(), message));
}

pub(crate) fn open_archived(state: &mut State, row: &crate::state::HistoryEntry) {
    use crate::state::{WorkspaceTab, WorkspaceTabSlot, open_workspace_tab, select_workspace};
    let agent_id = row.agent_id.clone();
    let tab = WorkspaceTab::ArchivedAgent {
        agent_id: agent_id.clone(),
    };
    let slot = WorkspaceTabSlot::Other(tab.clone());
    if let Some(owner) = state.workspace_tabs.iter().find_map(|(id, layout)| {
        layout
            .panes()
            .any(|(pane, _)| pane.slots.contains(&slot))
            .then(|| id.clone())
    }) {
        state.page = Page::Workspace;
        select_workspace(state, &owner);
        open_workspace_tab(state, tab);
        state.retry_archived_timeline(&agent_id);
        return;
    }
    let workspace = state
        .workspaces
        .iter()
        .find(|ws| Some(&ws.id) == row.workspace_id.as_ref())
        .or_else(|| state.selected_workspace())
        .or_else(|| state.workspaces.first());
    let Some(workspace) = workspace.map(|ws| ws.id.clone()) else {
        let message = crate::i18n::tr(
            state.settings.lang(),
            "このエージェントはアーカイブされています",
        );
        crate::sidebar_archive::toast(state, message);
        return;
    };
    state.page = Page::Workspace;
    select_workspace(state, &workspace);
    load_archived(state, row);
    open_workspace_tab(state, tab);
}

/// Reads the conversation of an archived agent.
pub(crate) fn load_archived(state: &mut State, row: &crate::state::HistoryEntry) {
    let agent_id = row.agent_id.clone();
    let mut session = crate::state::AgentSession {
        id: agent_id.clone(),
        title: row.title.clone(),
        provider: row.provider.clone(),
        ..Default::default()
    };
    session.config.cwd = row.cwd.clone();
    state.history_controls.archived_tabs.insert(
        agent_id.clone(),
        crate::state::ArchivedTab {
            session,
            workspace_id: row.workspace_id.clone(),
            ..Default::default()
        },
    );
    state.request_archived_timeline(&agent_id, None);
}

/// Whether a tab of a workspace shows the archived agent.
pub(crate) fn has_archived_tab(state: &State, agent_id: &str) -> bool {
    let slot = crate::state::WorkspaceTabSlot::Other(crate::state::WorkspaceTab::ArchivedAgent {
        agent_id: agent_id.to_owned(),
    });
    let mut layouts = state.workspace_tabs.values();
    layouts.any(|layout| layout.panes().any(|(pane, _)| pane.slots.contains(&slot)))
}

// Share the sender-link cache so a cold launch can also resolve an archived agent.
pub(crate) fn history_target(state: &State, link: &AgentLink) -> PeerLookup {
    for history in [&state.history_controls.archived, &state.history] {
        if let HistoryState::Loaded(rows) = history
            && let Some(row) = rows
                .iter()
                .find(|r| r.archived && r.agent_id == link.agent_id)
        {
            return PeerLookup::Resolved(Some(Box::new(row.clone())));
        }
    }
    let key = (link.server_id.clone(), link.agent_id.clone());
    let mut peers = state.peer_senders.borrow_mut();
    if let Some(lookup) = peers.get(&key) {
        return lookup.clone();
    }
    if state.is_connected()
        && let Some(commands) = &state.bridge_commands
        && commands
            .send(crate::bridge::BridgeCommand::FetchPeer {
                server_id: link.server_id.clone(),
                agent_id: link.agent_id.clone(),
            })
            .is_ok()
    {
        peers.insert(key, PeerLookup::Pending);
        return PeerLookup::Pending;
    }
    PeerLookup::Failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn agent_link_round_trip() {
        for (url, server, agent) in [
            ("paseo://h/s/agent/abc/.", "s", "abc"),
            ("paseo://h/s/agent/abc/%2E", "s", "abc"),
            ("paseo://h/s/agent/x/../abc", "s", "abc"),
            ("paseo://h/s/agent/x/%2E%2e/abc", "s", "abc"),
            ("paseo://h/s/agent/abc//.%2e", "s", "abc"),
            ("paseo://h/s/agent/x/%2e./abc", "s", "abc"),
            ("paseo://h/server/agent/abc", "server", "abc"),
            (
                "PASEO://H//%20a%2Fb/agent//%E9%9B%AA+%252F%20/?#",
                "a/b",
                "雪+%2F",
            ),
        ] {
            assert_eq!(
                parse_agent_link(url),
                Some(AgentLink {
                    server_id: server.into(),
                    agent_id: agent.into(),
                })
            );
        }
    }

    fn connected_host(server_id: &str, label: &str) -> paseo_protocol::ConnectedHost {
        serde_json::from_value(serde_json::json!({
            "registrationId": format!("reg-{server_id}"), "serverId": server_id, "label": label,
            "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
            "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
            "nextRetryAt":null, "error":null
        }))
        .unwrap()
    }

    fn remote_workspace(id: &str, agents: &[&str]) -> crate::state::Workspace {
        crate::state::Workspace {
            server_id: "remote".into(),
            id: id.into(),
            name: id.into(),
            project_id: "remote-project".into(),
            project_name: "Remote".into(),
            agents: agents
                .iter()
                .map(|agent| crate::state::AgentSession {
                    id: (*agent).into(),
                    title: (*agent).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn remote_link_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "here".into(),
            features: ["connectedHosts".into()].into(),
            ..Default::default()
        });
        state
            .connected_hosts
            .push(connected_host("remote", "Build"));
        state.page = Page::History;
        state.pending_agent_link = Some(AgentLink {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
        });
        (state, received)
    }

    fn next_select_host(received: &std::sync::mpsc::Receiver<BridgeCommand>) -> Option<String> {
        received.try_iter().find_map(|command| match command {
            BridgeCommand::SelectHost { server_id, .. } if !server_id.is_empty() => Some(server_id),
            _ => None,
        })
    }

    #[test]
    fn remote_host_agent_link_switches_host_and_opens_its_workspace() {
        let (mut state, commands) = remote_link_state();

        resolve(&mut state);

        assert_eq!(state.page, Page::Workspace);
        assert_eq!(next_select_host(&commands).as_deref(), Some("remote"));
        assert!(state.pending_agent_link.is_some());
        assert!(state.remote_agent.is_none());
        // The link waits for the switched host's directory and agent list.
        resolve(&mut state);
        assert!(state.pending_agent_link.is_some());
        assert!(state.remote_agent.is_none());

        state.replace_live_workspaces(vec![
            crate::state::Workspace {
                id: "ws-other".into(),
                name: "other".into(),
                ..Default::default()
            },
            remote_workspace("ws-remote", &["agent-review"]),
        ]);
        assert_ne!(state.selected_workspace, "ws-remote");
        resolve(&mut state);

        assert!(state.pending_agent_link.is_none());
        assert!(state.remote_agent.is_none());
        assert_eq!(state.selected_workspace, "ws-remote");
        assert_eq!(state.selected_agent, "agent-review");
        assert_eq!(state.page, Page::Workspace);
    }

    #[test]
    fn remote_host_agent_link_falls_back_when_agent_is_missing() {
        let (mut state, commands) = remote_link_state();
        resolve(&mut state);
        assert_eq!(next_select_host(&commands).as_deref(), Some("remote"));

        state.replace_live_workspaces(vec![remote_workspace("ws-remote", &["someone-else"])]);
        resolve(&mut state);

        assert!(state.pending_agent_link.is_none());
        let view = state
            .remote_agent
            .as_ref()
            .expect("remote agent view fallback");
        assert_eq!(view.server_id, "remote");
        assert_eq!(view.agent_id, "agent-review");
        assert_eq!(view.host_label, "Build");
    }

    #[test]
    fn remote_host_agent_link_waits_for_connected_hosts() {
        let linked_state = |commands: std::sync::mpsc::Sender<BridgeCommand>| {
            let mut state = State::default();
            state.live_mode = true;
            state.bridge_commands = Some(commands);
            state.connection = crate::state::ConnectionStatus::Connected {
                endpoint: "test".into(),
            };
            state.server_info = Some(crate::state::ServerInfoView {
                server_id: "here".into(),
                features: ["connectedHosts".into()].into(),
                ..Default::default()
            });
            state.page = Page::History;
            state.pending_agent_link = Some(AgentLink {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
            });
            state
        };

        let (commands, received) = std::sync::mpsc::channel();
        let mut state = linked_state(commands);
        resolve(&mut state);
        assert_eq!(state.page, Page::History);
        assert_eq!(
            state.pending_agent_link,
            Some(AgentLink {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
            })
        );
        assert!(state.remote_agent.is_none());

        crate::state::apply_connected_hosts(
            &mut state,
            "here".into(),
            Ok(paseo_protocol::HostDirectory {
                self_host: paseo_protocol::HostDirectorySelf {
                    server_id: "here".into(),
                    label: "Manager".into(),
                },
                hosts: vec![connected_host("remote", "Build")],
            }),
        );
        resolve(&mut state);

        assert_eq!(state.page, Page::Workspace);
        assert!(state.pending_agent_link.is_some());
        assert!(state.remote_agent.is_none());
        assert_eq!(next_select_host(&received).as_deref(), Some("remote"));

        state.replace_live_workspaces(vec![remote_workspace("ws-remote", &["agent-review"])]);
        resolve(&mut state);
        assert_eq!(state.selected_workspace, "ws-remote");
        assert_eq!(state.selected_agent, "agent-review");
        assert!(state.pending_agent_link.is_none());
        assert!(state.remote_agent.is_none());

        // A failed first directory also ends the wait and drops the link.
        let (failed_commands, _failed_received) = std::sync::mpsc::channel();
        let mut failed = linked_state(failed_commands);
        resolve(&mut failed);
        assert!(failed.pending_agent_link.is_some());
        crate::state::apply_connected_hosts(&mut failed, "here".into(), Err("offline".into()));
        resolve(&mut failed);
        assert_eq!(failed.page, Page::History);
        assert!(failed.pending_agent_link.is_none());
        assert!(failed.remote_agent.is_none());
    }

    #[test]
    fn rejects_invalid_or_unsupported_links() {
        for url in [
            "paseo://h/s/agent/abc/..",
            "https://h/s/agent/a",
            "paseo://app/s/agent/a",
            "paseo://u@h/s/agent/a",
            "paseo://h:42/s/agent/a",
            "paseo://h/s/workspace/a",
            "paseo://h/s/agent/a/b",
            "paseo://h/s/agent/a?q",
            "paseo://h/s/agent/a#x",
            "paseo://h/%xx/agent/a",
            "paseo://h/s/agent/%0",
            "paseo://h/s/agent/%ff",
            "paseo://h/%20/agent/a",
        ] {
            assert_eq!(parse_agent_link(url), None, "{url}");
        }
    }
}
