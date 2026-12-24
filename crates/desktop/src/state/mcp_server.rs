//! The MCP Servers of the hosts: what their settings page shows, and the sign-ins that wait for
//! the owner (upstream `mcp-server/model.ts`).
use super::*;
use crate::mcp_apps::ConnectApp;
use paseo_protocol::{
    DaemonPermission, HostStatus, McpServerAccess, McpServerApproval, McpServerConfigPatch,
    McpServerPreset, McpServerStatus, TunnelProviderInfo,
};
use std::collections::{BTreeMap, BTreeSet};

/// What a host says about its MCP Server.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub enum McpServerPart {
    /// The host is too old to run one.
    Missing,
    /// The start of a connection: whether apps can sign in, and whether this device may read who
    /// reaches the server.
    Found {
        signs_in: bool,
        manages: bool,
    },
    Status(Result<McpServerStatus, String>),
    Access(Result<McpServerAccess, String>),
}

#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub enum McpServerAsk {
    Configure(Box<McpServerConfigPatch>),
    Providers,
    CreateToken(String, McpServerPreset),
    CreateCode(McpServerPreset),
    Revoke(String),
    Approve(String, McpServerPreset),
    Deny(String),
}

#[derive(Clone, PartialEq)]
#[doc(hidden)]
pub enum McpServerAnswer {
    Status(Box<McpServerStatus>),
    Providers(Vec<TunnelProviderInfo>),
    /// A new token or approval code. The host shows it once.
    Secret(String),
    Done,
}

impl std::fmt::Debug for McpServerAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Status(_) => "Status",
            Self::Providers(_) => "Providers",
            Self::Secret(_) => "Secret",
            Self::Done => "Done",
        })
    }
}

pub(crate) struct McpHost {
    pub signs_in: bool,
    pub manages: bool,
    pub status: Option<Result<McpServerStatus, String>>,
    pub access: Option<Result<McpServerAccess, String>>,
}

/// The owner's answer to one sign-in.
pub(crate) struct McpDecision {
    approval: String,
    pub preset: McpServerPreset,
    sent: Option<String>,
    pub error: Option<String>,
}

impl McpDecision {
    fn new(approval: &str) -> Self {
        Self {
            approval: approval.to_owned(),
            preset: McpServerPreset::Read,
            sent: None,
            error: None,
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.sent.is_some()
    }
}

#[derive(Default)]
pub(crate) struct McpServers {
    hosts: BTreeMap<String, McpHost>,
    /// The hosts the bridge watches apart from the shown one. `None` until it was told.
    watched: Option<Vec<String>>,
    /// Sign-ins the owner closed the prompt for. They stay listed in settings.
    dismissed: BTreeSet<String>,
    /// A sign-in the owner reopened from settings goes ahead of older ones.
    reviewing: Option<String>,
    decision: Option<McpDecision>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpMenu {
    AddTunnel,
    Tunnel,
    CustomUrl,
    SignIn,
    DefaultAccess,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum McpSheet {
    CustomUrl,
    Token,
    Code,
    Revoke {
        id: String,
        label: String,
    },
    /// The setup steps for an app, or the list to choose one from.
    Connect(Option<ConnectApp>),
}

/// The MCP Server page. Another host starts a new one.
pub(crate) struct McpPage {
    sent: Option<(String, McpServerAsk)>,
    failed: Option<(McpServerAsk, String)>,
    pub providers: Option<Result<Vec<TunnelProviderInfo>, String>>,
    providers_sent: Option<String>,
    pub menu: Option<McpMenu>,
    pub sheet: Option<McpSheet>,
    pub url: TextEdit,
    pub name: TextEdit,
    pub preset: McpServerPreset,
    /// The token or code the open sheet created.
    pub secret: Option<String>,
}

impl Default for McpPage {
    fn default() -> Self {
        Self {
            sent: None,
            failed: None,
            providers: None,
            providers_sent: None,
            menu: None,
            sheet: None,
            url: TextEdit::default(),
            name: TextEdit::default(),
            preset: McpServerPreset::Read,
            secret: None,
        }
    }
}

impl McpPage {
    pub(crate) fn pending(&self) -> bool {
        self.sent.is_some()
    }

    /// The change the host has not answered yet, so that switches show it at once.
    pub(crate) fn changing(&self) -> Option<&McpServerConfigPatch> {
        match &self.sent {
            Some((_, McpServerAsk::Configure(patch))) => Some(patch),
            _ => None,
        }
    }

    /// Why the last request failed, if it was one of `these`.
    pub(crate) fn failure(&self, these: impl Fn(&McpServerAsk) -> bool) -> Option<&str> {
        let (ask, error) = self.failed.as_ref()?;
        these(ask).then_some(error)
    }

    pub(crate) fn refused_change(
        &self,
        these: impl Fn(&McpServerConfigPatch) -> bool,
    ) -> Option<&str> {
        self.failure(|ask| matches!(ask, McpServerAsk::Configure(patch) if these(patch)))
    }
}

fn creates(ask: &McpServerAsk) -> bool {
    matches!(
        ask,
        McpServerAsk::CreateToken(..) | McpServerAsk::CreateCode(_)
    )
}

impl State {
    fn mcp_page_shown(&self) -> bool {
        self.page == Page::Settings && self.settings_section == SettingsSection::McpServer
    }

    /// The server of the host the settings page shows.
    pub(crate) fn mcp_host(&self) -> Option<&McpHost> {
        self.mcp.hosts.get(self.settings_target_server_id()?)
    }

    /// Forgets what the hosts said, but not which prompts the owner closed.
    pub(crate) fn mcp_disconnected(&mut self) {
        self.mcp.hosts.clear();
        self.mcp.watched = None;
        self.mcp.decision = None;
    }

    /// The hosts that need a connection of their own: every other one that is online. One that
    /// keeps its access from this device has no sign-in to ask about, only a settings page.
    fn mcp_watch_list(&self) -> Vec<String> {
        let displayed = displayed_host(self);
        let target = self
            .mcp_page_shown()
            .then(|| self.settings_target_server_id())
            .flatten();
        let online = self.connected_hosts.iter().filter_map(|host| {
            let id = host.server_id.as_option()?;
            let manages = host
                .permissions
                .as_ref()
                .is_none_or(|held| held.contains(&DaemonPermission::AccessManage));
            let online = host.enabled && host.status == HostStatus::Online;
            (online && (manages || target == Some(id))).then_some(id.as_str())
        });
        let hosts: BTreeSet<&str> = self
            .active_host
            .is_some()
            .then(|| host_id(self))
            .flatten()
            .into_iter()
            .chain(online)
            .filter(|id| Some(*id) != displayed)
            .collect();
        hosts.into_iter().map(str::to_owned).collect()
    }

    /// Takes reports about `host` without a bridge.
    pub(crate) fn watch_mcp_for_tests(&mut self, host: &str) {
        self.mcp.watched = Some(vec![host.to_owned()]);
    }

    pub(crate) fn tick_mcp(&mut self) {
        if !self.is_connected() {
            return;
        }
        let hosts = self.mcp_watch_list();
        if hosts != self.mcp.watched.as_deref().unwrap_or_default()
            && send_host_command(self, BridgeCommand::WatchMcpServers(hosts.clone()))
        {
            let displayed = displayed_host(self).map(str::to_owned);
            self.mcp
                .hosts
                .retain(|id, _| displayed.as_ref() == Some(id) || hosts.contains(id));
            self.mcp.watched = Some(hosts);
        }
        let page = &self.remote_settings.mcp;
        if self.mcp_page_shown()
            && page.providers.is_none()
            && page.providers_sent.is_none()
            && self.mcp_host().is_some()
        {
            self.fetch_tunnel_providers();
        }
    }

    pub(crate) fn fetch_tunnel_providers(&mut self) {
        self.remote_settings.mcp.providers = None;
        self.remote_settings.mcp.providers_sent = self.send_mcp(McpServerAsk::Providers);
    }

    fn send_mcp(&mut self, ask: McpServerAsk) -> Option<String> {
        let server_id = self.settings_target_server_id()?.to_owned();
        self.send_mcp_to(server_id, ask)
    }

    fn send_mcp_to(&mut self, server_id: String, ask: McpServerAsk) -> Option<String> {
        let request_id = paseo_client::new_request_id();
        let command = BridgeCommand::McpServer {
            server_id,
            request_id: request_id.clone(),
            ask,
        };
        send_host_command(self, command).then_some(request_id)
    }

    pub(crate) fn apply_mcp_part(&mut self, server_id: String, part: McpServerPart) {
        let watched = self.mcp.watched.as_deref().unwrap_or_default();
        // A connection that was given up can still have sent something.
        if displayed_host(self) != Some(&server_id) && !watched.contains(&server_id) {
            return;
        }
        let hosts = &mut self.mcp.hosts;
        match part {
            McpServerPart::Missing => {
                hosts.remove(&server_id);
            }
            McpServerPart::Found { signs_in, manages } => {
                let host = McpHost {
                    signs_in,
                    manages,
                    status: None,
                    access: None,
                };
                hosts.insert(server_id, host);
            }
            McpServerPart::Status(status) => {
                if let Some(host) = hosts.get_mut(&server_id) {
                    host.status = Some(status);
                }
            }
            McpServerPart::Access(access) => {
                if let Some(host) = hosts.get_mut(&server_id) {
                    host.access = Some(access);
                }
            }
        }
    }

    pub(crate) fn ask_mcp(&mut self, ask: McpServerAsk) {
        if self.remote_settings.mcp.pending() {
            return;
        }
        let sent = self.send_mcp(ask.clone());
        let lang = self.settings.lang();
        let page = &mut self.remote_settings.mcp;
        page.menu = None;
        page.failed = None;
        match sent {
            Some(request_id) => page.sent = Some((request_id, ask)),
            None => page.failed = Some((ask, tr(lang, "ホストが利用できません").to_owned())),
        }
    }

    pub(crate) fn configure_mcp(&mut self, patch: McpServerConfigPatch) {
        self.ask_mcp(McpServerAsk::Configure(Box::new(patch)));
    }

    pub(crate) fn open_mcp_sheet(&mut self, sheet: McpSheet) {
        self.close_mcp_sheet();
        let url = match self.mcp_host().and_then(|host| host.status.as_ref()) {
            Some(Ok(status)) => status.public_url.as_option().cloned(),
            _ => None,
        };
        let name = self.mcp_token_name(&sheet);
        let page = &mut self.remote_settings.mcp;
        page.failed = None;
        page.url = TextEdit::new(url.unwrap_or_default());
        page.name = TextEdit::new(name);
        page.preset = McpServerPreset::Read;
        page.sheet = Some(sheet);
    }

    pub(crate) fn close_mcp_sheet(&mut self) {
        let page = &mut self.remote_settings.mcp;
        page.menu = None;
        page.sheet = None;
        page.secret = None;
        // Nothing would show what it creates.
        page.sent.take_if(|(_, ask)| creates(ask));
    }

    /// What a new token is called unless the owner names it.
    fn mcp_token_name(&self, sheet: &McpSheet) -> String {
        let name = match sheet {
            McpSheet::Connect(Some(app)) => app.name(),
            _ => "マイアプリ",
        };
        tr(self.settings.lang(), name).to_owned()
    }

    pub(crate) fn create_mcp_secret(&mut self) {
        let page = &self.remote_settings.mcp;
        let Some(sheet) = &page.sheet else {
            return;
        };
        let preset = page.preset;
        let ask = if *sheet == McpSheet::Code {
            McpServerAsk::CreateCode(preset)
        } else {
            let label = match page.name.text.trim() {
                "" => self.mcp_token_name(sheet),
                name => name.to_owned(),
            };
            McpServerAsk::CreateToken(label, preset)
        };
        self.ask_mcp(ask);
    }

    /// The sign-in to ask the owner about now, and the host it is for.
    pub(crate) fn mcp_prompt(&self) -> Option<(&str, &McpServerApproval)> {
        let waiting = || {
            self.mcp.hosts.iter().flat_map(|(id, host)| {
                let access = host.access.iter().flatten();
                let approvals = access.filter_map(|access| access.approvals.as_ref());
                approvals.flatten().map(move |item| (id.as_str(), item))
            })
        };
        let reviewing =
            waiting().find(|(_, item)| self.mcp.reviewing.as_deref() == Some(item.id.as_str()));
        reviewing.or_else(|| waiting().find(|(_, item)| !self.mcp.dismissed.contains(&item.id)))
    }

    pub(crate) fn mcp_decision(&self, approval: &str) -> Option<&McpDecision> {
        let decision = self.mcp.decision.as_ref()?;
        (decision.approval == approval).then_some(decision)
    }

    pub(crate) fn edit_mcp_decision(&mut self, preset: McpServerPreset) {
        let Some(id) = self.mcp_prompt().map(|(_, item)| item.id.clone()) else {
            return;
        };
        if self.mcp_decision(&id).is_none() {
            self.mcp.decision = Some(McpDecision::new(&id));
        }
        if let Some(decision) = &mut self.mcp.decision {
            decision.preset = preset;
        }
    }

    pub(crate) fn decide_mcp_sign_in(&mut self, approve: bool) {
        let Some((server_id, id)) = self
            .mcp_prompt()
            .map(|(server_id, item)| (server_id.to_owned(), item.id.clone()))
        else {
            return;
        };
        let decision = self.mcp_decision(&id);
        if decision.is_some_and(McpDecision::pending) {
            return;
        }
        let preset = decision.map_or(McpServerPreset::Read, |decision| decision.preset);
        let ask = if approve {
            McpServerAsk::Approve(id.clone(), preset)
        } else {
            McpServerAsk::Deny(id.clone())
        };
        let sent = self.send_mcp_to(server_id, ask);
        let error = sent
            .is_none()
            .then(|| tr(self.settings.lang(), "ホストが利用できません").to_owned());
        self.mcp.decision = Some(McpDecision {
            preset,
            sent,
            error,
            ..McpDecision::new(&id)
        });
    }

    /// Stops asking about the sign-in without deciding it.
    pub(crate) fn dismiss_mcp_prompt(&mut self) {
        let Some(id) = self.mcp_prompt().map(|(_, item)| item.id.clone()) else {
            return;
        };
        self.mcp.reviewing.take_if(|reviewing| *reviewing == id);
        self.mcp.dismissed.insert(id);
        // Opened again, it starts with the least access.
        self.mcp.decision = None;
    }

    pub(crate) fn review_mcp_sign_in(&mut self, id: String) {
        self.mcp.dismissed.remove(&id);
        self.mcp.reviewing = Some(id);
    }

    pub(crate) fn apply_mcp_answer(
        &mut self,
        server_id: &str,
        request_id: &str,
        result: Result<McpServerAnswer, String>,
    ) {
        if let Some(decision) = &mut self.mcp.decision
            && decision.sent.as_deref() == Some(request_id)
        {
            decision.sent = None;
            match result {
                Ok(_) => {
                    // The host drops it from its list in a moment.
                    let id = decision.approval.clone();
                    self.mcp.reviewing.take_if(|reviewing| *reviewing == id);
                    self.mcp.dismissed.insert(id);
                }
                Err(error) => decision.error = Some(error),
            }
            return;
        }
        if self.settings_target_server_id() != Some(server_id) {
            return;
        }
        let page = &mut self.remote_settings.mcp;
        if page.providers_sent.as_deref() == Some(request_id) {
            page.providers_sent = None;
            page.providers = match result {
                Ok(McpServerAnswer::Providers(providers)) => Some(Ok(providers)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            };
            return;
        }
        let Some((_, ask)) = page.sent.take_if(|(id, _)| id == request_id) else {
            return;
        };
        match result {
            Err(error) => page.failed = Some((ask, error)),
            Ok(McpServerAnswer::Secret(secret)) => page.secret = Some(secret),
            Ok(McpServerAnswer::Status(status)) => {
                if page.sheet == Some(McpSheet::CustomUrl) {
                    page.sheet = None;
                }
                self.apply_mcp_part(server_id.to_owned(), McpServerPart::Status(Ok(*status)));
            }
            Ok(McpServerAnswer::Providers(_) | McpServerAnswer::Done) => {}
        }
    }
}

#[cfg(test)]
#[path = "mcp_server_tests.rs"]
mod tests;
