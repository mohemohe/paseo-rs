use crate::state::{HistoryState, Page, PeerLookup, State, displayed_host, select_agent};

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
        let known_host = state.connected_hosts.iter().any(|host| {
            host.server_id
                .as_option()
                .is_some_and(|id| id == &link.server_id)
        });
        if known_host {
            let server_id = link.server_id.clone();
            let agent_id = link.agent_id.clone();
            state.pending_agent_link = None;
            state.page = Page::Workspace;
            crate::sidebar_actions::open_peer_link(state, &server_id, &agent_id);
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
    let message = if !state.directory_loaded {
        return;
    } else if let Some(workspace) = state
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
    } else {
        match history_target(state, link) {
            PeerLookup::Pending => return,
            PeerLookup::Resolved(Some(row)) if row.archived => {
                state.pending_agent_link = None;
                open_archived(state, &row);
                return;
            }
            _ => "エージェントを開けませんでした",
        }
    };
    state.pending_agent_link = None;
    crate::sidebar_archive::toast(state, crate::i18n::tr(state.settings.lang(), message));
}

pub(crate) fn open_archived(state: &mut State, row: &crate::state::HistoryEntry) {
    use crate::state::{
        AgentSession, WorkspaceTab, WorkspaceTabSlot, open_workspace_tab, select_workspace,
    };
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
    let mut session = AgentSession {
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
            ..Default::default()
        },
    );
    state.request_archived_timeline(&agent_id, None);
    open_workspace_tab(state, tab);
}

// Share the sender-link cache so a cold launch can also resolve an archived agent.
fn history_target(state: &State, link: &AgentLink) -> PeerLookup {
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

    #[test]
    fn remote_host_agent_link_opens_remote_agent_view() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "here".into(),
            ..Default::default()
        });
        state.connected_hosts.push(
            serde_json::from_value(serde_json::json!({
                "registrationId":"r", "serverId":"remote", "label":"Build",
                "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
                "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
                "nextRetryAt":null, "error":null
            }))
            .unwrap(),
        );
        state.page = Page::History;
        state.pending_agent_link = Some(AgentLink {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
        });

        resolve(&mut state);

        assert_eq!(state.page, Page::Workspace);
        assert!(state.pending_agent_link.is_none());
        let view = state.remote_agent.as_ref().expect("remote agent view");
        assert_eq!(view.server_id, "remote");
        assert_eq!(view.agent_id, "agent-review");
        assert_eq!(view.host_label, "Build");
        assert!(view.loading);
        let commands: Vec<_> = received.try_iter().collect();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                BridgeCommand::WatchRemoteAgent { server_id, agent_id }
                    if server_id == "remote" && agent_id == "agent-review"
            )),
            "{commands:?}"
        );
        let fetch = commands
            .iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    server_id,
                    agent_id,
                    before,
                    ..
                } => Some((server_id, agent_id, before)),
                _ => None,
            })
            .expect("expected remote agent fetch");
        assert_eq!(fetch.0.as_str(), "remote");
        assert_eq!(fetch.1.as_str(), "agent-review");
        assert!(fetch.2.is_none());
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

        let host = serde_json::from_value(serde_json::json!({
            "registrationId":"r", "serverId":"remote", "label":"Build",
            "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
            "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
            "nextRetryAt":null, "error":null
        }))
        .unwrap();
        crate::state::apply_connected_hosts(
            &mut state,
            "here".into(),
            Ok(paseo_protocol::HostDirectory {
                self_host: paseo_protocol::HostDirectorySelf {
                    server_id: "here".into(),
                    label: "Manager".into(),
                },
                hosts: vec![host],
            }),
        );
        resolve(&mut state);

        assert_eq!(state.page, Page::Workspace);
        assert!(state.pending_agent_link.is_none());
        let view = state.remote_agent.as_ref().expect("remote agent view");
        assert_eq!(view.server_id, "remote");
        assert_eq!(view.agent_id, "agent-review");
        let commands: Vec<_> = received.try_iter().collect();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                BridgeCommand::WatchRemoteAgent { server_id, agent_id }
                    if server_id == "remote" && agent_id == "agent-review"
            )),
            "{commands:?}"
        );
        let fetch = commands
            .iter()
            .find_map(|command| match command {
                BridgeCommand::FetchRemoteAgent {
                    server_id,
                    agent_id,
                    ..
                } => Some((server_id, agent_id)),
                _ => None,
            })
            .expect("expected remote agent fetch");
        assert_eq!(fetch.0.as_str(), "remote");
        assert_eq!(fetch.1.as_str(), "agent-review");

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
