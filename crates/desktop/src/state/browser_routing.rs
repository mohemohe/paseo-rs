//! Which host a browser tab belongs to and how that host's browser proxy is reached.
//!
//! Every non-manager host this window talks to is reached through the manager with a routed
//! connection, so upstream's `classifyRoutedHost` decides whether its loopback URLs open in a
//! proxied workspace browser tab.

use super::*;
use crate::browser_proxy::classify::{
    HostBrowserConnectionState, HostBrowserFeatures, HostBrowserRouting, RoutedOrigin,
    classify_routed_host,
};
use crate::browser_tabs::BrowserProxyRoute;

impl State {
    /// The host a tab id names; empty resolves to the displayed host, then its workspace's host.
    pub(crate) fn resolve_browser_host(&self, server_id: &str) -> String {
        let server_id = server_id.trim();
        if !server_id.is_empty() {
            return server_id.to_owned();
        }
        let displayed = displayed_host_id(self);
        if !displayed.is_empty() {
            return displayed;
        }
        self.selected_workspace()
            .map(|workspace| workspace.server_id.trim().to_owned())
            .unwrap_or_default()
    }

    /// The host of a tab opened from the current view: the remote agent's host in the remote
    /// agent view, otherwise the displayed host.
    pub(crate) fn browser_tab_host(&self) -> String {
        if let Some(view) = &self.remote_agent
            && !view.server_id.trim().is_empty()
        {
            return view.server_id.clone();
        }
        let displayed = displayed_host_id(self);
        if !displayed.is_empty() {
            return displayed;
        }
        self.workspace_host(&self.selected_workspace)
    }

    /// The host that owns `workspace_id`, looking through the displayed and sidebar directories.
    pub(crate) fn workspace_host(&self, workspace_id: &str) -> String {
        self.workspaces
            .iter()
            .chain(
                self.host_directories
                    .values()
                    .flat_map(|directory| directory.workspaces.iter()),
            )
            .find(|workspace| workspace.id == workspace_id)
            .map(|workspace| workspace.server_id.trim())
            .filter(|host| !host.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| displayed_host_id(self))
    }

    pub(crate) fn connection_browser_state(&self) -> HostBrowserConnectionState {
        match self.connection {
            ConnectionStatus::Connected { .. } => HostBrowserConnectionState::Online,
            ConnectionStatus::Connecting { .. } => HostBrowserConnectionState::Connecting,
            ConnectionStatus::Disconnected { .. } => HostBrowserConnectionState::Offline,
        }
    }

    fn connected_host_browser_state(&self, server_id: &str) -> HostBrowserConnectionState {
        if let Some(host) = self
            .connected_hosts
            .iter()
            .find(|host| host.server_id.as_option().is_some_and(|id| id == server_id))
        {
            return match host.status {
                paseo_protocol::HostStatus::Online if host.enabled => {
                    HostBrowserConnectionState::Online
                }
                paseo_protocol::HostStatus::Connecting => HostBrowserConnectionState::Connecting,
                _ => HostBrowserConnectionState::Offline,
            };
        }
        // The remote agent view keeps working over the routed connection while the host is
        // missing from a stale directory; the window's own connection reports its state.
        if self
            .remote_agent
            .as_ref()
            .is_some_and(|view| view.server_id == server_id)
        {
            return self.connection_browser_state();
        }
        HostBrowserConnectionState::Offline
    }

    fn host_daemon_features(&self, server_id: &str) -> Option<HostBrowserFeatures> {
        if let Some(info) = self
            .server_info
            .as_ref()
            .filter(|info| info.server_id == server_id)
        {
            return Some(HostBrowserFeatures::from_feature_set(&info.features));
        }
        if let Some(info) = self
            .remote_settings
            .info
            .as_ref()
            .filter(|info| info.server_id == server_id)
        {
            return Some(HostBrowserFeatures::from_feature_set(&info.features));
        }
        self.remote_host_features
            .get(server_id)
            .map(HostBrowserFeatures::from_feature_set)
    }

    /// Upstream `classifyHostBrowserRouting` for the hosts this desktop reaches: the manager is
    /// local, and every other host is connected through it with a routed connection.
    pub(crate) fn host_browser_routing(&self, server_id: &str) -> HostBrowserRouting {
        let host = self.resolve_browser_host(server_id);
        let Some(manager) = host_id(self).map(str::to_owned) else {
            return HostBrowserRouting::Local;
        };
        if host.is_empty() || host == manager {
            return HostBrowserRouting::Local;
        }
        let host_state = if self.active_host.as_deref() == Some(host.as_str()) {
            self.connection_browser_state()
        } else {
            self.connected_host_browser_state(&host)
        };
        let host_features = self.host_daemon_features(&host);
        let origin = Some(RoutedOrigin {
            state: self.connection_browser_state(),
            features: manager_info(self)
                .map(|info| HostBrowserFeatures::from_feature_set(&info.features)),
            target_available: self.browser_proxy_connect_listen.is_some()
                && self.browser_proxy_home.is_some(),
        });
        classify_routed_host(host_state, host_features, origin)
    }

    /// Ensures this host's browser proxy is running and registered with the webviews.
    /// Local hosts need none; remote hosts report whether a proxied tab can be opened.
    pub(crate) fn ensure_browser_proxy_for_host(&mut self, server_id: &str) -> bool {
        let host = self.resolve_browser_host(server_id);
        match self.host_browser_routing(&host) {
            HostBrowserRouting::Local => {
                self.pending_browser_proxy_hosts.remove(&host);
                self.pending_browser_proxy_feature_requests.remove(&host);
                true
            }
            routing if !routing.is_remote_supported() => false,
            _ => {
                let (Some(connect_listen), Some(home)) = (
                    self.browser_proxy_connect_listen.clone(),
                    self.browser_proxy_home.clone(),
                ) else {
                    return false;
                };
                match crate::browser_proxy::host::HostBrowserProxy::acquire(
                    connect_listen.as_str(),
                    &home,
                    crate::bridge::desktop_identity(),
                    Some(host.clone()),
                ) {
                    Ok(proxy) => {
                        let port = proxy.port();
                        let route = BrowserProxyRoute {
                            port,
                            server_id: host.clone(),
                        };
                        self.browser_proxies.insert(host.clone(), proxy);
                        self.browser_tabs.borrow_mut().set_proxy(&host, Some(route));
                        self.pending_browser_proxy_hosts.remove(&host);
                        self.pending_browser_proxy_feature_requests.remove(&host);
                        true
                    }
                    Err(_) => {
                        self.browser_proxies.remove(&host);
                        self.browser_tabs.borrow_mut().set_proxy(&host, None);
                        false
                    }
                }
            }
        }
    }

    /// Retries restored browser tabs whose host features or connection state were not known
    /// yet when the layout was restored (#652). Hosts that still cannot be proxied stay pending
    /// so their tabs keep waiting instead of loading against this Mac's loopback.
    pub(crate) fn retry_pending_browser_proxies(&mut self) {
        if self.pending_browser_proxy_hosts.is_empty() {
            self.pending_browser_proxy_feature_requests.clear();
            return;
        }
        let hosts = std::mem::take(&mut self.pending_browser_proxy_hosts);
        for host in hosts {
            if !self
                .browsers
                .values()
                .any(|browser| browser.server_id == host)
            {
                continue;
            }
            if self.ensure_browser_proxy_for_host(&host) {
                continue;
            }
            self.pending_browser_proxy_hosts.insert(host.clone());
            self.request_pending_browser_proxy_features(&host);
        }
        let pending = &self.pending_browser_proxy_hosts;
        self.pending_browser_proxy_feature_requests
            .retain(|host| pending.contains(host));
    }

    /// Asks the bridge for a pending host's handshake so its daemon features are known before
    /// its restored browser tabs establish a proxy (#652). A request is not repeated while one
    /// is in flight, for a host that is offline, or once its features are known.
    fn request_pending_browser_proxy_features(&mut self, host: &str) {
        let online = self.connected_hosts.iter().any(|connected| {
            connected.enabled
                && connected.status == paseo_protocol::HostStatus::Online
                && connected.server_id.as_option().is_some_and(|id| id == host)
        });
        if !online {
            // A host that went offline may need a fresh handshake when it returns.
            self.pending_browser_proxy_feature_requests.remove(host);
            return;
        }
        if self.host_daemon_features(host).is_some()
            || self.pending_browser_proxy_feature_requests.contains(host)
        {
            return;
        }
        if send_host_command(
            self,
            BridgeCommand::FetchRemoteSettings {
                server_id: host.to_owned(),
            },
        ) {
            self.pending_browser_proxy_feature_requests
                .insert(host.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BridgeEvent, ConnectListen};
    use crate::sidebar_actions::open_timeline_link;
    use crate::state::{
        MockOutgoingAction, ServerInfoRole, ServerInfoView, Workspace, apply_server_info,
        select_host,
    };

    fn capable() -> BTreeSet<String> {
        ["networkTunnel".into(), "routedNetworkTunnel".into()].into()
    }

    fn connected(server_id: &str, features: BTreeSet<String>) -> State {
        let mut state = State::default();
        let (commands, _received) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = ConnectionStatus::Connected {
            endpoint: "manager".into(),
        };
        state.browser_proxy_connect_listen = Some(ConnectListen::new("http://127.0.0.1:6767"));
        state.browser_proxy_home = Some(std::env::temp_dir());
        apply_server_info(
            &mut state,
            ServerInfoView {
                server_id: "manager".into(),
                features: capable(),
                ..Default::default()
            },
            ServerInfoRole::Manager,
        );
        if server_id != "manager" {
            select_host(&mut state, server_id);
            apply_server_info(
                &mut state,
                ServerInfoView {
                    server_id: server_id.into(),
                    features,
                    ..Default::default()
                },
                ServerInfoRole::Routed(server_id.into()),
            );
            state.workspaces = vec![Workspace {
                id: "ws-remote".into(),
                server_id: server_id.into(),
                ..Default::default()
            }];
            state.directory_loaded = true;
            state.selected_workspace = "ws-remote".into();
        }
        state
    }

    #[test]
    fn host_browser_routing_classifies_manager_local_and_routed_remote() {
        let mut state = connected("manager", capable());
        assert_eq!(
            state.host_browser_routing("manager"),
            HostBrowserRouting::Local
        );
        assert_eq!(state.host_browser_routing(""), HostBrowserRouting::Local);

        state = connected("peer", capable());
        assert_eq!(
            state.host_browser_routing("peer"),
            HostBrowserRouting::Remote {
                support: crate::browser_proxy::classify::RemoteBrowserSupport::Supported
            }
        );
        // The origin manager must advertise the routed tunnel feature too.
        state.manager_server_info = Some(ServerInfoView {
            server_id: "manager".into(),
            features: ["networkTunnel".into()].into(),
            ..Default::default()
        });
        assert_eq!(
            state.host_browser_routing("peer"),
            HostBrowserRouting::Remote {
                support: crate::browser_proxy::classify::RemoteBrowserSupport::DaemonUpdateRequired
            }
        );
    }

    #[test]
    fn pending_browser_proxy_fetches_host_features_once_and_retries_when_reply_arrives() {
        let capable: BTreeSet<String> =
            ["networkTunnel".into(), "routedNetworkTunnel".into()].into();
        let mut manager_features = capable.clone();
        manager_features.insert("connectedHosts".into());
        let (commands, received) = std::sync::mpsc::channel();
        let (events, incoming) = std::sync::mpsc::channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(commands),
            bridge_events: Some(incoming),
            connection: ConnectionStatus::Connected {
                endpoint: "manager".into(),
            },
            browser_proxy_connect_listen: Some(ConnectListen::new("http://127.0.0.1:6767")),
            browser_proxy_home: Some(std::env::temp_dir()),
            ..Default::default()
        };
        apply_server_info(
            &mut state,
            ServerInfoView {
                server_id: "manager".into(),
                features: manager_features,
                ..Default::default()
            },
            ServerInfoRole::Manager,
        );
        state.workspaces = vec![Workspace {
            id: "ws-remote".into(),
            server_id: "manager".into(),
            ..Default::default()
        }];
        state.directory_loaded = true;
        state.selected_workspace = "ws-remote".into();
        assert!(state.open_browser_tab_for_host("peer", Some("http://127.0.0.1:8080/".into())));
        state.pending_browser_proxy_hosts.insert("peer".into());
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        let connected_hosts = || BridgeEvent::ConnectedHosts {
            server_id: "manager".into(),
            result: Ok(paseo_protocol::HostDirectory {
                self_host: paseo_protocol::HostDirectorySelf {
                    server_id: "manager".into(),
                    label: "Manager".into(),
                },
                hosts: vec![
                    serde_json::from_value(serde_json::json!({
                        "registrationId": "reg-peer", "serverId": "peer", "label": "peer",
                        "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
                        "status": "online", "targetDescription": "remote",
                        "lastOnlineAt": null, "nextRetryAt": null, "error": null
                    }))
                    .unwrap(),
                ],
            }),
        };
        let fetch_settings = |received: &std::sync::mpsc::Receiver<BridgeCommand>| {
            received
                .try_iter()
                .filter_map(|command| match command {
                    BridgeCommand::FetchRemoteSettings { server_id } => Some(server_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // The host's connection event requests its handshake so its features become known.
        events.send(connected_hosts()).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert_eq!(fetch_settings(&received), ["peer"]);
        assert!(!rt.state.browser_proxies.contains_key("peer"));

        // While the request is unanswered, another directory update does not repeat it.
        events.send(connected_hosts()).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert!(fetch_settings(&received).is_empty());

        // The handshake reply brings the features; the proxy is established from them.
        events
            .send(BridgeEvent::RemoteSettings {
                server_id: "peer".into(),
                info: Some(ServerInfoView {
                    server_id: "peer".into(),
                    features: capable.clone(),
                    ..Default::default()
                }),
                config: Ok(serde_json::json!({})),
            })
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        assert_eq!(rt.state.remote_host_features.get("peer"), Some(&capable));
        assert!(rt.state.browser_proxies.contains_key("peer"));
        assert!(!rt.state.pending_browser_proxy_hosts.contains("peer"));
        assert!(
            !rt.state
                .pending_browser_proxy_feature_requests
                .contains("peer")
        );
    }

    #[test]
    fn remote_host_loopback_link_opens_a_tab_attached_to_that_host() {
        let mut state = connected("peer", capable());
        state.live_mode = false;

        open_timeline_link(&mut state, None, "http://localhost:5173");

        assert_eq!(state.browsers.len(), 1);
        let browser = state.browsers.values().next().unwrap();
        assert_eq!(browser.server_id, "peer");
        assert_eq!(browser.workspace_id, "ws-remote");
        assert_eq!(browser.url, "http://localhost:5173");
        assert!(state.outgoing_actions.is_empty());
        assert!(state.browser_proxies.contains_key("peer"));

        // A non-loopback URL still opens externally, and the manager's links stay local.
        open_timeline_link(&mut state, None, "https://example.com/");
        open_timeline_link(&mut state, Some("manager"), "http://localhost:5173");
        assert_eq!(
            state.outgoing_actions,
            [
                MockOutgoingAction::ExternalUrlRequested {
                    url: "https://example.com/".into()
                },
                MockOutgoingAction::ExternalUrlRequested {
                    url: "http://localhost:5173".into()
                },
            ]
        );
        assert_eq!(state.browsers.len(), 1);
    }

    #[test]
    fn remote_agent_view_loopback_link_opens_a_tab_for_the_agents_host() {
        let mut state = connected("manager", capable());
        state.live_mode = false;
        state.workspaces = vec![Workspace {
            id: "ws-local".into(),
            server_id: "manager".into(),
            ..Default::default()
        }];
        state.directory_loaded = true;
        state.selected_workspace = "ws-local".into();
        state.remote_host_features.insert("peer".into(), capable());
        state.open_remote_agent("peer", "agent-review");

        open_timeline_link(&mut state, Some("peer"), "http://127.0.0.1:8080/");

        assert_eq!(state.browsers.len(), 1);
        let browser = state.browsers.values().next().unwrap();
        assert_eq!(browser.server_id, "peer");
        assert_eq!(browser.url, "http://127.0.0.1:8080/");
        assert!(state.outgoing_actions.is_empty());
        assert!(state.browser_proxies.contains_key("peer"));
        // Opening the link from the remote agent view leaves it (#627).
        assert!(state.remote_agent.is_none());

        // Opening a browser tab from the remote agent view uses that agent's host too.
        state.open_remote_agent("peer", "agent-review");
        state.open_browser_tab(Some("https://example.org/".into()));
        assert_eq!(state.browsers.len(), 2);
        assert!(
            state
                .browsers
                .values()
                .find(|browser| browser.url == "https://example.org/")
                .is_some_and(|browser| browser.server_id == "peer")
        );
    }

    #[test]
    fn browser_tab_opened_from_remote_agent_view_is_shown() {
        let mut state = connected("manager", capable());
        state.live_mode = false;
        state.workspaces = vec![Workspace {
            id: "ws-local".into(),
            server_id: "manager".into(),
            ..Default::default()
        }];
        state.directory_loaded = true;
        state.selected_workspace = "ws-local".into();
        state.remote_host_features.insert("peer".into(), capable());
        state.open_remote_agent("peer", "agent-review");
        assert!(state.remote_agent.is_some());

        assert!(state.ensure_browser_proxy_for_host("peer"));
        assert!(state.open_browser_tab_for_host("peer", Some("http://localhost:5173/".into())));

        // view.rs shows remote_agent::panel while remote_agent is set; the tab needs the
        // workspace pane instead.
        assert!(state.remote_agent.is_none());
        assert!(matches!(
            state.active_tab,
            crate::state::ActiveTab::Other(crate::state::WorkspaceTab::Browser { .. })
        ));
        let browser = state.browsers.values().next().unwrap();
        assert_eq!(browser.server_id, "peer");
    }

    #[test]
    fn remote_host_loopback_service_url_opens_a_host_tab_before_asking() {
        let mut state = connected("peer", capable());
        state.live_mode = false;
        state.settings.service_url_behavior = crate::preferences::ServiceUrlBehavior::External;
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|state, tx| {
            crate::sidebar_actions::open_service_url(state, tx, "http://localhost:3000");
        });
        assert_eq!(rt.state.browsers.len(), 1);
        let browser = rt.state.browsers.values().next().unwrap();
        assert_eq!(browser.server_id, "peer");
        assert_eq!(browser.url, "http://localhost:3000");
        assert!(rt.state.outgoing_actions.is_empty());

        // The manager's loopback service URL keeps the configured external behavior.
        let mut state = connected("manager", capable());
        state.live_mode = false;
        state.settings.service_url_behavior = crate::preferences::ServiceUrlBehavior::External;
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|state, tx| {
            crate::sidebar_actions::open_service_url(state, tx, "http://localhost:3000");
        });
        assert!(rt.state.browsers.is_empty());
        assert_eq!(
            rt.state.outgoing_actions,
            [crate::state::MockOutgoingAction::ExternalUrlRequested {
                url: "http://localhost:3000".into()
            }]
        );
    }
}
