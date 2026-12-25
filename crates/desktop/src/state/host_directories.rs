use super::*;

/// The sidebar-visible directory of a host that is not currently displayed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostWorkspaceDirectory {
    pub workspaces: Vec<Workspace>,
    pub projects: Vec<ProjectInfo>,
    /// What plugins read of it.
    pub entities: std::sync::Arc<paseo_plugin_ui::PluginEntities>,
    pub loaded: bool,
    pub machine_kind: Option<String>,
    /// The revision of each project's icon, for the projects that can have one.
    pub icon_revisions: BTreeMap<String, String>,
}

impl State {
    /// Fetches the workspace directory of every connected host except the displayed one.
    pub(crate) fn fetch_host_workspace_directories(&mut self) {
        if !self.is_connected() {
            return;
        }
        let displayed = displayed_host_id(self);
        let manager = host_id(self).map(str::to_owned);
        let mut targets: Vec<String> = self
            .connected_hosts
            .iter()
            .filter(|host| host.enabled && host.status == paseo_protocol::HostStatus::Online)
            .filter_map(|host| host.server_id.as_option().cloned())
            .filter(|id| *id != displayed)
            .collect();
        // While another host is displayed the manager's own directory is not on the events
        // connection, so it is read like any other host and kept live the same way (#622).
        if let Some(manager) = manager
            && manager != displayed
            && !targets.contains(&manager)
        {
            targets.push(manager);
        }
        for server_id in targets {
            let _ = send_host_command(
                self,
                BridgeCommand::FetchHostWorkspaceDirectory { server_id },
            );
        }
    }

    pub(crate) fn apply_host_workspace_directory(
        &mut self,
        server_id: String,
        result: Result<HostWorkspaceDirectory, String>,
    ) {
        // The displayed host's session directory is authoritative while it is shown.
        if displayed_host_id(self) == server_id {
            return;
        }
        if let Ok(directory) = result {
            let command = BridgeCommand::HostEntities {
                server_id: server_id.clone(),
                entities: directory.entities.clone(),
            };
            if let Some(commands) = self.bridge_commands.as_ref().filter(|_| self.live_mode) {
                let _ = commands.send(command);
            }
            self.host_directories.insert(server_id, directory);
        }
    }

    /// Switches to the host of a terminal whose notification launched the app, once the hosts
    /// are known.
    pub(crate) fn follow_clicked_terminal(&mut self) {
        let displayed = displayed_host_id(self);
        let Some(pending) = self
            .pending_host_workspace
            .take_if(|pending| pending.terminal.is_some() && pending.server_id != displayed)
        else {
            return;
        };
        let online = self.connected_hosts.iter().any(|host| {
            host.server_id.as_option() == Some(&pending.server_id)
                && host.enabled
                && host.status == paseo_protocol::HostStatus::Online
        });
        if displayed.is_empty()
            || !online && !self.connected_hosts_loaded && self.manager_supports("connectedHosts")
        {
            self.pending_host_workspace = Some(pending);
        } else if online || host_id(self) == Some(pending.server_id.as_str()) {
            select_host(self, &pending.server_id);
            if displayed_host_id(self) == pending.server_id {
                self.pending_host_workspace = Some(pending);
            }
        } else {
            let message = tr(self.settings.lang(), "ホストが接続されていません");
            crate::sidebar_archive::toast(self, message);
        }
    }

    /// Selects a workspace requested before its host's directory arrived.
    pub(crate) fn resolve_pending_host_workspace(&mut self) {
        let Some(pending) = self.pending_host_workspace.clone() else {
            return;
        };
        if displayed_host_id(self) != pending.server_id || !self.directory_loaded {
            return;
        }
        self.pending_host_workspace = None;
        if let Some(project) = pending.project {
            crate::sidebar_actions::new_workspace_in(self, project);
            return;
        }
        if self.workspaces.iter().any(|w| w.id == pending.workspace_id) {
            self.page = Page::Workspace;
            select_workspace(self, &pending.workspace_id);
            if let Some(file) = pending.file {
                crate::sidebar_actions::open_pending_host_file(self, &file);
            }
            if let Some(terminal_id) = pending.terminal {
                open_workspace_tab(self, WorkspaceTab::Terminal { terminal_id });
            }
        }
    }
}
