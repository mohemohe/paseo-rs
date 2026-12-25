//! Workspace navigation and the durable subset of the desktop tab strip.
use super::*;
use crate::browser::{BrowserState, DEFAULT_PROFILE, normalize_profile};
use crate::preferences::PullRequestLocation;
use crate::theme_variants::VARIANTS;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Layout {
    pub(super) visits: Vec<String>,
    pub(super) explicit: bool,
    pub(super) dirty: bool,
    pub(super) maximized_pane: Option<(String, u64)>,
    /// Each unfocused pane's last toolbar density, keyed by workspace and pane id.
    pane_toolbar_density: BTreeMap<(String, u64), composer::Density>,
    focus: Option<bool>,
    /// The saved workspaces whose pull request was found before.
    pull_requests: BTreeSet<String>,
    /// The chats each workspace showed, the last one at the end.
    chats: BTreeMap<String, Vec<WorkspaceTabSlot>>,
    pending_path: Option<PathBuf>,
    store: Option<Store>,
}

struct Store {
    path: PathBuf,
    server: String,
    restored: bool,
    saved: Document,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Document<T = WorkspaceLayout<Tabs>> {
    version: u32,
    workspaces: BTreeMap<String, T>,
    last_workspace: Option<Selection>,
    focus_mode: bool,
    #[serde(default)]
    pull_requests: BTreeSet<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Selection {
    server_key: String,
    workspace_id: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Tabs {
    #[serde(default)]
    id: u64,
    order: Vec<TabId>,
    selected: Option<TabId>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum TabId {
    WorkingDiff {
        working_diff: (),
    },
    PullRequest {
        pull_request: (),
    },
    File {
        path: String,
    },
    Setup {
        setup: (),
    },
    Agent(String),
    ProviderSubagent {
        parent_agent_id: String,
        subagent_id: String,
    },
    Panel {
        plugin_id: String,
        panel_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
    },
    Browser {
        browser_id: String,
        url: String,
        #[serde(default = "default_profile")]
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    Terminal {
        terminal_id: String,
    },
}

fn default_profile() -> String {
    DEFAULT_PROFILE.into()
}

impl State {
    /// Saves the tab layout with the next flush.
    pub(crate) fn mark_layout_dirty(&mut self) {
        self.layout.dirty = true;
    }
}

fn is_chat(slot: &WorkspaceTabSlot) -> bool {
    matches!(
        slot,
        WorkspaceTabSlot::Agent(_) | WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { .. })
    )
}

impl TabId {
    fn from_slot(
        slot: &WorkspaceTabSlot,
        browsers: &BTreeMap<String, BrowserState>,
    ) -> Option<Self> {
        match slot {
            WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff) => {
                Some(Self::WorkingDiff { working_diff: () })
            }
            WorkspaceTabSlot::Other(WorkspaceTab::PullRequest) => {
                Some(Self::PullRequest { pull_request: () })
            }
            WorkspaceTabSlot::Other(WorkspaceTab::File { path }) => {
                Some(Self::File { path: path.clone() })
            }
            WorkspaceTabSlot::Other(WorkspaceTab::Setup) => Some(Self::Setup { setup: () }),
            WorkspaceTabSlot::Agent(id) => Some(Self::Agent(id.clone())),
            WorkspaceTabSlot::Other(WorkspaceTab::ProviderSubagent { parent, id }) => {
                Some(Self::ProviderSubagent {
                    parent_agent_id: parent.clone(),
                    subagent_id: id.clone(),
                })
            }
            WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id }) => {
                let browser = browsers.get(browser_id)?;
                Some(Self::Browser {
                    browser_id: browser_id.clone(),
                    url: browser.url.clone(),
                    profile: browser.profile.clone(),
                    server_id: (!browser.server_id.trim().is_empty())
                        .then(|| browser.server_id.clone()),
                })
            }
            WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel {
                plugin_id,
                panel_id,
                agent_id,
            }) => Some(Self::Panel {
                agent_id: agent_id.clone(),
                // The layout is the host's already.
                plugin_id: super::split_host_plugin(plugin_id).0.to_owned(),
                panel_id: panel_id.clone(),
            }),
            WorkspaceTabSlot::Other(WorkspaceTab::Terminal { terminal_id }) => {
                Some(Self::Terminal {
                    terminal_id: terminal_id.clone(),
                })
            }
            _ => None,
        }
    }

    fn slot(&self) -> WorkspaceTabSlot {
        match self {
            Self::File { path } => {
                WorkspaceTabSlot::Other(WorkspaceTab::File { path: path.clone() })
            }
            Self::WorkingDiff { .. } => WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff),
            Self::PullRequest { .. } => WorkspaceTabSlot::Other(WorkspaceTab::PullRequest),
            Self::Setup { .. } => WorkspaceTabSlot::Other(WorkspaceTab::Setup),
            Self::Agent(id) => WorkspaceTabSlot::Agent(id.clone()),
            Self::ProviderSubagent {
                parent_agent_id,
                subagent_id,
            } => WorkspaceTabSlot::Other(WorkspaceTab::ProviderSubagent {
                parent: parent_agent_id.clone(),
                id: subagent_id.clone(),
            }),
            Self::Browser { browser_id, .. } => WorkspaceTabSlot::Other(WorkspaceTab::Browser {
                browser_id: browser_id.clone(),
            }),
            Self::Panel {
                plugin_id,
                panel_id,
                agent_id,
            } => WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel {
                agent_id: agent_id.clone(),
                plugin_id: plugin_id.clone(),
                panel_id: panel_id.clone(),
            }),
            Self::Terminal { terminal_id } => WorkspaceTabSlot::Other(WorkspaceTab::Terminal {
                terminal_id: terminal_id.clone(),
            }),
        }
    }
}

impl Document {
    fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(doc) if doc.version == 2 => return doc,
                result => {
                    if let Ok(old) = serde_json::from_slice::<Document<Tabs>>(&bytes)
                        && old.version == 1
                    {
                        // Migrate every server, including workspaces not opened
                        // this session. Keep v1 dirty until the first flush.
                        return Self {
                            version: 1,
                            workspaces: old
                                .workspaces
                                .into_iter()
                                .map(|(key, tabs)| {
                                    (
                                        key,
                                        WorkspaceLayout {
                                            focused_pane_id: tabs.id,
                                            side_pane_id: None,
                                            root: SplitNode::Pane(tabs),
                                        },
                                    )
                                })
                                .collect(),
                            last_workspace: old.last_workspace,
                            focus_mode: old.focus_mode,
                            pull_requests: old.pull_requests,
                        };
                    }
                    match result {
                        Ok(doc) => eprintln!("Ignoring desktop layout version {}", doc.version),
                        Err(err) => eprintln!("Ignoring invalid desktop layout: {err}"),
                    }
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => eprintln!("Cannot read desktop layout: {err}"),
        }
        Self {
            version: 2,
            workspaces: BTreeMap::new(),
            last_workspace: None,
            focus_mode: false,
            pull_requests: BTreeSet::new(),
        }
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = fs::File::create_new(&tmp)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec(self)?)?;
            drop(file);
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

impl State {
    /// The last toolbar density measured for an unfocused pane of a workspace.
    pub(crate) fn pane_toolbar_density(
        &self,
        workspace_id: &str,
        pane: u64,
    ) -> Option<composer::Density> {
        self.layout
            .pane_toolbar_density
            .get(&(workspace_id.to_owned(), pane))
            .copied()
    }

    pub(crate) fn set_pane_toolbar_density(
        &mut self,
        workspace_id: &str,
        pane: u64,
        density: composer::Density,
    ) {
        self.layout
            .pane_toolbar_density
            .insert((workspace_id.to_owned(), pane), density);
    }

    /// Drops a closed pane's density so a later pane reusing its id starts neutral (#549).
    pub(crate) fn forget_pane_toolbar_density(&mut self, workspace_id: &str, pane: u64) {
        self.layout
            .pane_toolbar_density
            .remove(&(workspace_id.to_owned(), pane));
    }

    pub(crate) fn set_layout_store_path(&mut self, path: impl Into<PathBuf>) {
        self.layout.focus = None;
        self.layout.pending_path = Some(path.into());
        self.layout.store = None;
    }

    pub(crate) fn connect_layout(&mut self, server_id: &str, endpoint: &str) {
        self.watch_setup();
        self.file_events = None;
        let server = if server_id.is_empty() {
            endpoint
        } else {
            server_id
        };
        if let Some(path) = self.layout.pending_path.take() {
            let saved = Document::load(&path);
            // A shortcut used while connecting takes precedence over the saved mode.
            self.layout.focus.get_or_insert(saved.focus_mode);
            self.layout.pull_requests.clone_from(&saved.pull_requests);
            self.layout.store = Some(Store {
                path,
                server: server.to_owned(),
                restored: false,
                saved,
            });
        } else if let Some(store) = &mut self.layout.store
            && store.server != server
        {
            store.server = server.to_owned();
            store.restored = false;
            self.layout.visits.clear();
            self.workspace_tabs.clear();
            self.files.clear();
            self.publish_unsaved();
            self.clear_browser_tabs();
        }
    }

    /// Allows the next directory replacement to restore the saved layouts again after a failed
    /// host switch rolled the displayed host back.
    pub(crate) fn reset_layout_restore(&mut self) {
        if let Some(store) = &mut self.layout.store {
            store.restored = false;
        }
    }

    // The bridge gates Directory on both lists being loaded. Do not consume
    // startup state on an empty placeholder or before connection.
    // `shown` are the workspaces whose layout was restored for the saved directory, which this
    // one replaces: what the user did to them since stays.
    pub(super) fn restore_layout(&mut self, shown: Option<BTreeSet<String>>) -> bool {
        if self
            .layout
            .store
            .as_ref()
            .is_none_or(|store| store.restored && shown.is_none())
            || self.workspaces.is_empty()
        {
            return false;
        }
        let fallback_host = super::displayed_host_id(self);
        let plugin_host = self.active_host.clone();
        let mut restored_hosts = BTreeSet::new();
        let Some(store) = &mut self.layout.store else {
            return false;
        };
        let server = &store.server;
        let shown = shown.filter(|_| store.restored);
        store.restored = true;
        if !self.layout.explicit
            && shown.is_none()
            && let Some(last) = &store.saved.last_workspace
            && last.server_key == *server
            && self.workspaces.iter().any(|w| {
                w.id == last.workspace_id && (self.sidebar_layout.show_background || !w.background)
            })
        {
            self.selected_workspace = last.workspace_id.clone();
        }
        for ws in &self.workspaces {
            if shown.as_ref().is_some_and(|shown| shown.contains(&ws.id)) {
                continue;
            }
            let Some(saved) = store.saved.workspaces.get(&format!("{server}:{}", ws.id)) else {
                continue;
            };
            let mut seen = Vec::new();
            let mut browsers = BTreeMap::new();
            // Order and selection both refer to the old numeric ID.
            let mut migrated = BTreeMap::new();
            let mut restore_slot = |id: &TabId| {
                let mut slot = id.slot();
                if let WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id }) = &mut slot
                    && browser_id.parse::<u64>().is_ok()
                {
                    *browser_id = migrated
                        .entry(browser_id.clone())
                        .or_insert_with(paseo_client::new_request_id)
                        .clone();
                }
                if let WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel { plugin_id, .. }) =
                    &mut slot
                    && let Some(host) = &plugin_host
                {
                    *plugin_id = super::host_plugin_id(host, plugin_id);
                }
                slot
            };
            let root = saved.root.map_panes(&mut |tabs| {
                let mut pane = Pane {
                    id: tabs.id,
                    ..Default::default()
                };
                for id in &tabs.order {
                    let slot = restore_slot(id);
                    if seen.contains(&slot) {
                        continue;
                    }
                    match (&slot, id) {
                        (_, TabId::Agent(agent))
                            if !ws.agents.iter().any(|a| a.id == *agent)
                                || self.pending_archives.contains_key(agent) =>
                        {
                            continue;
                        }
                        (
                            WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id }),
                            TabId::Browser {
                                url,
                                profile,
                                server_id,
                                ..
                            },
                        ) => {
                            if browser_id.is_empty() || self.browsers.contains_key(browser_id) {
                                continue;
                            }
                            let host = match server_id.as_deref().map(str::trim) {
                                Some(host) if !host.is_empty() => host.to_owned(),
                                _ if ws.server_id.trim().is_empty() => fallback_host.clone(),
                                _ => ws.server_id.clone(),
                            };
                            let mut browser = BrowserState::new(&ws.id, &host, Some(url.clone()));
                            browser.profile = normalize_profile(profile).into();
                            if !host.is_empty() && host != fallback_host {
                                restored_hosts.insert(host);
                            }
                            browsers.insert(browser_id.clone(), browser);
                        }
                        _ => (),
                    }
                    seen.push(slot.clone());
                    pane.slots.push(slot);
                }
                pane.selected = tabs.selected.as_ref().map(&mut restore_slot);
                pane.repair_selection();
                pane
            });
            let mut layout = WorkspaceLayout {
                root,
                focused_pane_id: saved.focused_pane_id,
                side_pane_id: saved.side_pane_id,
            };
            if !layout.root.validate(&mut BTreeSet::new(), 1) {
                continue;
            }
            if let Some(side) = layout.side_pane_id
                && !layout.panes().any(|(pane, _)| pane.id == side)
            {
                layout.side_pane_id = None;
            }
            self.layout.dirty |= !migrated.is_empty();
            for (id, browser) in &browsers {
                self.browser_tabs
                    .borrow_mut()
                    .set_profile(id, &browser.profile);
            }
            self.browsers.extend(browsers);
            if !layout.panes().any(|(_, focused)| focused) {
                let first = layout.panes().next().unwrap().0.id;
                layout.focused_pane_id = first;
            }
            layout.prune_empty();
            let previous = self.workspace_tabs.entry(ws.id.clone()).or_default();
            // Agents absent from the file retain directory order. Also keep
            // tabs opened while waiting for the initial directory.
            let target = if ws.id == self.selected_workspace {
                layout.focused_pane_id
            } else {
                layout.panes().next().unwrap().0.id
            };
            let dest = layout.pane_mut(target).unwrap();
            for (pane, _) in previous.panes() {
                dest.slots
                    .extend(pane.slots.iter().filter(|s| !seen.contains(s)).cloned());
            }
            dest.repair_selection();
            if self.layout.explicit
                && ws.id == self.selected_workspace
                && let Some(active) = &previous.focused().selected
            {
                let owner = layout
                    .panes()
                    .find(|(p, _)| p.slots.contains(active))
                    .map(|(p, _)| p.id);
                if let Some(id) = owner {
                    layout.focused_pane_id = id;
                    layout.focused_mut().select(Some(active.clone()));
                }
            }
            *previous = layout;
        }
        // Webviews open each tab through its own host's proxy; restore also needs the proxy
        // routes for hosts other than the displayed one. Until a host's features and connection
        // state arrive its tab stays pending rather than loading against this Mac's loopback (#652).
        for host in restored_hosts {
            if !self.ensure_browser_proxy_for_host(&host) {
                self.pending_browser_proxy_hosts.insert(host);
            }
        }
        // A pending host that is already online still needs its features fetched.
        self.retry_pending_browser_proxies();
        !self.layout.explicit && shown.is_none()
    }

    /// Adds a tab for the selected workspace's pull request the first time it is found, without
    /// selecting it (upstream `autoOpenWorkspacePullRequest`). The explorer always has its own.
    pub(crate) fn add_found_pull_request(&mut self) -> bool {
        let Some(store) = self.layout.store.as_ref().filter(|store| store.restored) else {
            return false;
        };
        let Some(narrow) = self.narrow_window.get() else {
            return false;
        };
        // A narrow window has the explorer only, and nowhere to show it while that is closed.
        if self.page != Page::Workspace
            || (narrow && !self.explorer_open)
            || self.selected_pull_request().is_none()
        {
            return false;
        }
        let key = format!("{}:{}", store.server, self.selected_workspace);
        if self.layout.pull_requests.contains(&key) {
            return false;
        }
        let add = !narrow
            && self.settings.pull_request_location != PullRequestLocation::Explorer
            && self.explorer_tab() != crate::explorer::ExplorerTab::PullRequest
            && !self.pull_request_in_main();
        if add {
            let side = (self.settings.pull_request_location == PullRequestLocation::Side)
                .then(|| self.ensure_side_pane())
                .flatten();
            let pane = self
                .workspace_tabs
                .get_mut(&self.selected_workspace)
                .and_then(|layout| {
                    let first = layout.panes().next()?.0.id;
                    layout.pane_mut(side.unwrap_or(first))
                });
            // As the only tab it would replace the draft that shows without one: wait for a tab.
            let Some(pane) = pane.filter(|pane| side.is_some() || !pane.slots.is_empty()) else {
                return false;
            };
            let slot = WorkspaceTabSlot::Other(WorkspaceTab::PullRequest);
            pane.slots.push(slot);
            pane.repair_selection();
        }
        self.layout.pull_requests.insert(key);
        self.layout.dirty = true;
        if add {
            // A side panel made for it shows it at once.
            self.sync_changes();
        }
        add
    }

    pub(crate) fn set_browser_profile(&mut self, id: &str, slug: &str) {
        let Some(browser) = self.browsers.get_mut(id) else {
            return;
        };
        let profile = normalize_profile(slug);
        if profile != slug {
            return;
        }
        browser.profile_input = None;
        if profile == browser.profile {
            return;
        }
        browser.profile = profile.into();
        browser.page_title = None;
        browser.loading = false;
        browser.webview_error = None;
        self.browser_tabs.borrow_mut().set_profile(id, profile);
        self.layout.dirty = true;
    }

    pub(crate) fn flush_layout(&mut self) {
        if !self.layout.dirty || self.layout.store.is_none() {
            return;
        }
        // A host switch clears the displayed directory before the next host's arrives. Never
        // overwrite the previous host's saved layouts with that empty placeholder.
        if !self.directory_loaded || self.saved_directory.is_some() {
            return;
        }
        self.layout.dirty = false;
        self.remember_workspace_tab();
        let Some(store) = &mut self.layout.store else {
            return;
        };
        let mut doc = store.saved.clone();
        doc.version = 2;
        doc.focus_mode = self.layout.focus.unwrap_or_default();
        if store.restored {
            let server = &store.server;
            let prefix = format!("{server}:");
            doc.workspaces.retain(|key, _| !key.starts_with(&prefix));
            doc.pull_requests.clone_from(&self.layout.pull_requests);
            doc.pull_requests.retain(|key| {
                key.strip_prefix(&prefix)
                    .is_none_or(|id| self.workspaces.iter().any(|ws| ws.id == id))
            });
            for ws in &self.workspaces {
                let Some(layout) = self.workspace_tabs.get(&ws.id) else {
                    continue;
                };
                let from_slot = |slot: &WorkspaceTabSlot| TabId::from_slot(slot, &self.browsers);
                doc.workspaces.insert(
                    format!("{prefix}{}", ws.id),
                    WorkspaceLayout {
                        focused_pane_id: layout.focused_pane_id,
                        side_pane_id: layout.side_pane_id,
                        root: layout.root.map_panes(&mut |pane| Tabs {
                            id: pane.id,
                            order: pane.slots.iter().filter_map(from_slot).collect(),
                            selected: pane.selected.as_ref().and_then(from_slot),
                        }),
                    },
                );
            }
            doc.last_workspace = (!self.selected_workspace.is_empty()).then(|| Selection {
                server_key: server.clone(),
                workspace_id: self.selected_workspace.clone(),
            });
        }
        if doc != store.saved {
            match doc.save(&store.path) {
                Ok(()) => store.saved = doc,
                Err(err) => eprintln!("Cannot save desktop layout: {err}"),
            }
        }
    }

    /// Notes that the active tab was opened from `parent`, a tab of the same workspace.
    pub(crate) fn remember_parent_tab(
        &mut self,
        workspace: &str,
        parent: Option<WorkspaceTabSlot>,
    ) {
        let (Some(parent), Some(child)) = (parent, self.active_slot()) else {
            return;
        };
        if workspace == self.selected_workspace && parent != child {
            self.tab_parents
                .retain(|(ws, tab, _)| ws != workspace || *tab != child);
            self.tab_parents.push((workspace.to_owned(), child, parent));
        }
    }

    pub(crate) fn active_slot(&self) -> Option<WorkspaceTabSlot> {
        match &self.active_tab {
            ActiveTab::Agent => {
                if let Some((ws, id)) = &self.compose.pending_selection
                    && ws == &self.selected_workspace
                {
                    return Some(WorkspaceTabSlot::PendingAgent(id.clone()));
                }
                self.selected_agent()
                    .map(|a| WorkspaceTabSlot::Agent(a.id.clone()))
            }
            ActiveTab::Other(tab) => Some(WorkspaceTabSlot::Other(tab.clone())),
        }
    }

    /// The chat of the selected workspace that was used last. One that shows comes first: opening
    /// a tab of another pane passes over the chat that pane had.
    pub(crate) fn last_chat(&self) -> Option<&WorkspaceTabSlot> {
        let layout = self.selected_workspace_layout()?;
        let used = self.layout.chats.get(&self.selected_workspace);
        let used = || used.into_iter().flatten().rev();
        let shown = || {
            let root = self.maximized_pane().unwrap_or(&layout.root);
            root.leaves().filter_map(|pane| pane.selected.as_ref())
        };
        used()
            .find(|chat| shown().any(|slot| slot == *chat))
            .or_else(|| shown().find(|slot| is_chat(slot)))
            .or_else(|| {
                used().find(|chat| layout.panes().any(|(pane, _)| pane.slots.contains(chat)))
            })
    }

    pub(super) fn remember_workspace_tab(&mut self) {
        let slot = self.active_slot();
        if let Some(chat) = slot.as_ref().filter(|slot| is_chat(slot)) {
            let chats = &mut self.layout.chats;
            let chats = chats.entry(self.selected_workspace.clone()).or_default();
            chats.retain(|used| used != chat);
            chats.push(chat.clone());
        }
        for (id, browser) in &mut self.browsers {
            if !matches!(&slot, Some(WorkspaceTabSlot::Other(WorkspaceTab::Browser { browser_id })) if browser_id == id)
            {
                browser.profile_input = None;
            }
        }
        if let Some(layout) = self.workspace_tabs.get_mut(&self.selected_workspace) {
            let pane = layout.focused_mut();
            if slot.as_ref().is_some_and(|s| pane.slots.contains(s)) {
                pane.select(slot);
            } else {
                pane.repair_selection();
            }
        }
    }

    pub(super) fn restore_workspace_tab(&mut self) {
        self.selected_agent = self.first_workspace_agent(&self.selected_workspace);
        self.active_tab = ActiveTab::Agent;
        if let Some(slot) = self
            .workspace_tabs
            .get(&self.selected_workspace)
            .and_then(|l| l.focused().selected.as_ref())
        {
            match slot {
                WorkspaceTabSlot::Agent(id) => self.selected_agent.clone_from(id),
                WorkspaceTabSlot::Other(tab) => self.active_tab = ActiveTab::Other(tab.clone()),
                WorkspaceTabSlot::PendingAgent(id) => {
                    self.compose.pending_selection =
                        Some((self.selected_workspace.clone(), id.clone()));
                }
            }
        }
    }

    pub(super) fn visit_workspace(&mut self) {
        self.layout.dirty = true;
        if !self.selected_workspace.is_empty() {
            self.layout
                .visits
                .retain(|id| id != &self.selected_workspace);
            self.layout
                .visits
                .insert(0, self.selected_workspace.clone());
        }
    }
}

// These entry points are consumed by the tab rail and shortcut dispatch.
#[allow(dead_code)]
impl State {
    pub(crate) fn workspace_visits(&self) -> &[String] {
        &self.layout.visits
    }

    pub(crate) fn move_workspace_tab(
        &mut self,
        workspace_id: &str,
        from: usize,
        to: usize,
    ) -> bool {
        let Some(layout) = self.workspace_tabs.get_mut(workspace_id) else {
            return false;
        };
        let tabs = &mut layout.focused_mut().slots;
        if from == to || from >= tabs.len() || to >= tabs.len() {
            return false;
        }
        let slot = tabs.remove(from);
        tabs.insert(to, slot);
        self.layout.dirty = true;
        true
    }

    fn focusable_tabs(&self) -> impl Iterator<Item = &WorkspaceTabSlot> {
        self.selected_workspace_tabs()
            .iter()
            .filter(|s| !matches!(s, WorkspaceTabSlot::PendingAgent(_)))
    }

    pub(crate) fn select_workspace_tab_at(&mut self, index: usize) -> bool {
        self.select_slot(self.selected_workspace_tabs().get(index).cloned())
    }

    pub(crate) fn select_slot(&mut self, slot: Option<WorkspaceTabSlot>) -> bool {
        match slot {
            Some(WorkspaceTabSlot::Agent(id)) => {
                select_agent(self, &self.selected_workspace.clone(), &id)
            }
            Some(WorkspaceTabSlot::Other(tab)) => select_workspace_tab(self, &tab),
            _ => return false,
        }
        true
    }

    pub(crate) fn select_adjacent_workspace_tab(&mut self, delta: isize) -> bool {
        let count = self.focusable_tabs().count();
        if count == 0 {
            return false;
        }
        let active = self.active_slot();
        let current = self
            .focusable_tabs()
            .position(|slot| Some(slot) == active.as_ref())
            .unwrap_or(0);
        let index = (current + delta.rem_euclid(count as isize) as usize) % count;
        let slot = self.focusable_tabs().nth(index).cloned();
        self.select_slot(slot)
    }

    pub(crate) fn close_active_tab(&mut self) -> bool {
        self.active_slot()
            .is_some_and(|tab| crate::tab_menu::close(self, tab))
    }

    pub(crate) fn toggle_settings(&mut self) {
        if self.page == Page::Settings {
            close_settings(self)
        } else {
            open_settings(self)
        }
    }

    pub(crate) fn cycle_theme_preference(&mut self) {
        let first = [
            ThemePreference::Light,
            ThemePreference::Dark,
            ThemePreference::System,
        ];
        let variants = VARIANTS.iter().map(|v| ThemePreference::Variant(v.setting));
        let mut themes = first.into_iter().chain(variants);
        themes.find(|theme| *theme == self.theme_preference);
        set_theme_preference(self, themes.next().unwrap_or(ThemePreference::Light));
    }

    pub(crate) fn focus_mode(&self) -> bool {
        self.layout.focus.unwrap_or_default()
    }
    pub(crate) fn toggle_focus_mode(&mut self) {
        let header_menu = match self.open_menu {
            Some(
                ShellMenu::Workspace
                | ShellMenu::Editor
                | ShellMenu::Git
                | ShellMenu::Scripts
                | ShellMenu::PluginHeader,
            ) => true,
            Some(ShellMenu::PluginPill) => {
                let open = self.open_plugin_pill();
                open.is_some_and(|open| open.agent_id.is_none())
            }
            _ => false,
        };
        if !self.focus_mode() && header_menu {
            set_open_menu(self, None);
        }
        self.layout.maximized_pane = None;
        self.layout.focus = Some(!self.focus_mode());
        self.layout.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WorkspaceTabSlot::{Agent, PendingAgent};

    #[test]
    fn plugin_panel_target_round_trip_preserves_legacy_json() {
        for agent_id in [None, Some("missing".to_owned())] {
            let slot = WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel {
                plugin_id: "p".into(),
                panel_id: "details".into(),
                agent_id: agent_id.clone(),
            });
            let saved = TabId::from_slot(&slot, &BTreeMap::new()).unwrap();
            let json = serde_json::to_string(&saved).unwrap();
            if agent_id.is_none() {
                assert_eq!(json, r#"{"plugin_id":"p","panel_id":"details"}"#);
            }
            assert_eq!(serde_json::from_str::<TabId>(&json).unwrap().slot(), slot);
        }
    }

    const A: &str = "ws-paseo";
    const B: &str = "ws-plugins";

    #[test]
    fn reorder_and_reconcile_keep_identity_and_pending_position() {
        let mut s = State::default();
        assert!(!s.move_workspace_tab(A, 0, 0));
        assert!(!s.move_workspace_tab(A, 2, 0));
        assert!(!s.move_workspace_tab(A, 1, 2));
        assert!(s.move_workspace_tab(A, 0, 1));
        s.workspace_tabs
            .get_mut(A)
            .unwrap()
            .focused_mut()
            .slots
            .insert(1, PendingAgent("new".into()));
        assert!(s.move_workspace_tab(A, 1, 0));
        s.reconcile_workspace_tabs();
        s.workspaces[0].agents.push(AgentSession {
            id: "new".into(),
            ..Default::default()
        });
        s.reconcile_workspace_tabs();
        assert_eq!(
            s.selected_workspace_tabs(),
            [
                Agent("new".into()),
                Agent("agent-review".into()),
                Agent("agent-claude".into())
            ]
        );
        assert_eq!(s.selected_agent, "agent-claude");
    }

    #[test]
    fn remembers_agents_and_drafts_and_prunes_visits() {
        let mut s = State::default();
        select_agent(&mut s, A, "agent-review");
        select_workspace(&mut s, B);
        open_new_agent_tab(&mut s);
        let draft = s.active_tab.clone();
        select_workspace(&mut s, A);
        assert_eq!(s.selected_agent, "agent-review");
        assert_eq!(s.workspace_visits(), [A, B]);
        select_workspace(&mut s, B);
        assert_eq!(s.active_tab, draft);
        assert_eq!(s.workspace_visits(), [B, A]);
        let mut rows = s.workspaces.clone();
        rows.retain(|ws| ws.id != B);
        s.replace_live_workspaces(rows);
        assert_eq!(s.workspace_visits(), [A]);
        assert_eq!(s.selected_agent, "agent-review");
    }

    #[test]
    fn navigation_skips_pending_wraps_and_closes_other_tabs() {
        let mut s = State::default();
        s.workspace_tabs
            .get_mut(A)
            .unwrap()
            .focused_mut()
            .slots
            .insert(1, PendingAgent("pending".into()));
        assert!(s.select_adjacent_workspace_tab(-1));
        assert_eq!(s.selected_agent, "agent-review");
        assert!(s.select_adjacent_workspace_tab(1));
        assert_eq!(s.selected_agent, "agent-claude");
        assert!(!s.select_workspace_tab_at(1));
        assert_eq!(s.selected_agent, "agent-claude");
        assert!(s.select_workspace_tab_at(2));
        assert_eq!(s.selected_agent, "agent-review");
        assert!(!s.select_workspace_tab_at(3));
        assert!(s.close_active_tab());
        open_new_agent_tab(&mut s);
        open_plugin_panel_tab(&mut s, "plugin", "panel");
        assert!(s.close_active_tab());
        assert!(s.close_active_tab());
        assert!(s.close_active_tab());
        assert!(!s.close_active_tab());
        s.toggle_settings();
        assert_eq!(s.page, Page::Settings);
        s.toggle_settings();
        assert_eq!(s.page, Page::Workspace);
        set_theme_preference(&mut s, ThemePreference::Light);
        for theme in [
            ThemePreference::Dark,
            ThemePreference::System,
            ThemePreference::Variant(ThemeSetting::Zinc),
        ] {
            s.cycle_theme_preference();
            assert_eq!(s.theme_preference, theme);
        }
        set_theme_preference(&mut s, ThemePreference::Variant(ThemeSetting::PureBlack));
        s.cycle_theme_preference();
        assert_eq!(s.theme_preference, ThemePreference::Light);
    }

    fn seed(path: &Path) {
        let mut s = State::default();
        s.set_layout_store_path(path);
        s.connect_layout("", "local mock endpoint");
        s.replace_live_workspaces(s.workspaces.clone());
        s.move_workspace_tab(A, 0, 1);
        select_agent(&mut s, A, "agent-review");
        select_workspace(&mut s, B);
        open_new_agent_tab(&mut s);
        open_plugin_panel_tab(&mut s, "p", "panel");
        s.workspace_tabs
            .get_mut(B)
            .unwrap()
            .focused_mut()
            .slots
            .push(PendingAgent("pending".into()));
        s.toggle_focus_mode();
        s.flush_layout();
        let json = fs::read_to_string(path).unwrap();
        assert!(!json.contains("pending"));
        assert!(!json.contains("NewAgent"));
        assert!(json.contains("local mock endpoint:ws-paseo"));
    }

    #[test]
    fn plugin_agent_tabs_survive_restart_even_when_an_agent_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = |remove_review: bool| {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local mock endpoint");
            let mut rows = s.workspaces.clone();
            if remove_review {
                rows[0].agents.retain(|agent| agent.id != "agent-review");
            }
            s.replace_live_workspaces(rows);
            s
        };
        let mut s = restart(false);
        for id in ["agent-claude", "agent-review"] {
            open_targeted_panel_tab(&mut s, "p", "details", Some(id.into()));
        }
        s.flush_layout();
        let restored = restart(true);
        assert_eq!(restored.active_tab, s.active_tab);
        assert!(!restored.plugin_agent_available("agent-review"));
        assert_eq!(
            restored
                .selected_workspace_tabs()
                .iter()
                .filter(|slot| {
                    matches!(
                        slot,
                        WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel { .. })
                    )
                })
                .count(),
            2
        );
    }

    #[test]
    fn browser_round_trip_preserves_order_selection_and_only_committed_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = || {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local mock endpoint");
            s.replace_live_workspaces(s.workspaces.clone());
            s
        };
        let mut s = restart();
        s.open_browser_tab(None);
        s.open_browser_tab(Some("https://example.org/".into()));
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = s.active_tab.clone() else {
            panic!("expected active browser");
        };
        assert!(s.move_workspace_tab(A, s.selected_workspace_tabs().len() - 1, 0));
        s.flush_layout();
        s.browsers.get_mut(&browser_id).unwrap().address =
            TextEdit::new("http://localhost:8080/test");
        s.commit_browser_address(&browser_id);
        s.flush_layout();
        s.set_browser_profile(&browser_id, "work");
        assert!(s.layout.dirty);
        s.browsers.get_mut(&browser_id).unwrap().address = TextEdit::new("draft");
        s.flush_layout();

        let mut restored = restart();
        assert_eq!(restored.active_tab, s.active_tab);
        assert_eq!(
            restored.selected_workspace_tabs(),
            s.selected_workspace_tabs()
        );
        let browser = &restored.browsers[&browser_id];
        assert_eq!(browser.url, "http://localhost:8080/test");
        assert_eq!(browser.address.text, browser.url);
        assert_eq!(browser.profile, "work");
        assert_eq!(restored.browsers.len(), 2);
        assert!(restored.browsers.values().any(|b| b.url.is_empty()));
        assert!(restored.select_adjacent_workspace_tab(1));
        assert_eq!(restored.active_tab, ActiveTab::Agent);
        assert!(restored.select_workspace_tab_at(0));
        assert!(restored.close_active_tab());
        restored.flush_layout();
        assert!(!restart().browsers.contains_key(&browser_id));
    }

    #[test]
    fn a_found_pull_request_gets_one_tab_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = |location| {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local mock endpoint");
            s.settings.pull_request_location = location;
            s.narrow_window.set(Some(false));
            let mut rows = s.workspaces.clone();
            rows.iter_mut().for_each(|ws| ws.pull_request = None);
            s.replace_live_workspaces(rows);
            s
        };
        let find = |s: &mut State| {
            let mut rows = s.workspaces.clone();
            rows.iter_mut()
                .for_each(|ws| ws.pull_request = Some(crate::state::mock_pull_request(12)));
            s.replace_live_workspaces(rows);
            s.add_found_pull_request();
        };
        let tab = WorkspaceTab::PullRequest;
        let mut s = restart(PullRequestLocation::Main);
        // The width is unknown before the first frame.
        s.narrow_window.set(None);
        find(&mut s);
        assert!(!s.pull_request_in_main());
        let active = s.active_tab.clone();
        // Nor in a narrow window without the explorer.
        s.narrow_window.set(Some(true));
        s.explorer_open = false;
        find(&mut s);
        assert!(!s.pull_request_in_main());
        s.narrow_window.set(Some(false));
        // Nor as the only tab, which would replace the draft of a workspace without agents.
        let id = s.selected_workspace.clone();
        let layout = s.workspace_tabs.remove(&id).unwrap();
        s.workspaces
            .iter_mut()
            .for_each(|ws| ws.pull_request = Some(crate::state::mock_pull_request(12)));
        assert!(!s.add_found_pull_request());
        s.workspace_tabs.insert(id, layout);
        assert!(s.add_found_pull_request());
        find(&mut s);
        assert!(s.pull_request_in_main());
        assert_eq!(s.active_tab, active);
        s.flush_layout();

        let mut s = restart(PullRequestLocation::Main);
        find(&mut s);
        assert!(s.pull_request_in_main());
        close_workspace_tab(&mut s, &tab);
        find(&mut s);
        assert!(!s.pull_request_in_main());
        s.flush_layout();
        let mut s = restart(PullRequestLocation::Main);
        find(&mut s);
        assert!(!s.pull_request_in_main());

        // Beside the chats, still without taking the focus; the panel is known after a restart.
        fs::remove_file(&path).unwrap();
        let mut s = restart(PullRequestLocation::Side);
        find(&mut s);
        let layout = s.selected_workspace_layout().unwrap();
        let side = layout.panes().last().unwrap().0;
        assert_eq!(side.slots, [WorkspaceTabSlot::Other(tab.clone())]);
        assert_eq!(layout.side_pane_id, Some(side.id));
        assert_ne!(layout.focused_pane_id, side.id);
        assert_eq!(s.active_tab, active);
        s.flush_layout();
        let s = restart(PullRequestLocation::Side);
        let layout = s.selected_workspace_layout().unwrap();
        assert_eq!(
            layout.side_pane_id,
            Some(layout.panes().last().unwrap().0.id)
        );

        // Beside a draft too, which keeps its pane.
        fs::remove_file(&path).unwrap();
        let mut s = restart(PullRequestLocation::Side);
        let id = s.selected_workspace.clone();
        for ws in &mut s.workspaces {
            ws.agents.clear();
        }
        s.workspace_tabs.insert(id, Default::default());
        s.selected_agent.clear();
        s.sync_composer_owner();
        find(&mut s);
        let tabs = |s: &State| {
            let layout = s.selected_workspace_layout().unwrap();
            let panes = layout
                .panes()
                .map(|(pane, focused)| (pane.slots.len(), focused));
            panes.collect::<Vec<_>>()
        };
        assert_eq!(tabs(&s), [(0, true), (1, false)]);
        assert_eq!(s.active_tab, ActiveTab::Agent);
        s.flush_layout();
        let mut s = State::default();
        s.set_layout_store_path(&path);
        s.connect_layout("srv", "local mock endpoint");
        let mut rows = s.workspaces.clone();
        rows.iter_mut().for_each(|ws| ws.agents.clear());
        s.replace_live_workspaces(rows);
        assert_eq!(tabs(&s), [(0, true), (1, false)]);

        // The explorer has its tab already, and that counts as found.
        for narrow in [false, true] {
            fs::remove_file(&path).unwrap();
            let mut s = restart(if narrow {
                PullRequestLocation::Main
            } else {
                PullRequestLocation::Explorer
            });
            s.explorer_open = true;
            s.narrow_window.set(Some(narrow));
            find(&mut s);
            s.settings.pull_request_location = PullRequestLocation::Main;
            s.narrow_window.set(Some(false));
            find(&mut s);
            assert!(!s.pull_request_in_main());
            s.flush_layout();
        }
    }

    #[test]
    fn browser_old_layout_defaults_profile() {
        let TabId::Browser {
            profile, server_id, ..
        } = serde_json::from_str(r#"{"browser_id":"1","url":""}"#).unwrap()
        else {
            panic!()
        };
        assert_eq!(profile, "default");
        assert_eq!(server_id, None);
    }

    #[test]
    fn browser_round_trip_preserves_tab_host() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = || {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local mock endpoint");
            let mut rows = s.workspaces.clone();
            rows[0].server_id = "owner".into();
            s.replace_live_workspaces(rows);
            s
        };
        let mut s = restart();
        assert!(s.open_browser_tab_for_host("peer", Some("http://localhost:5173/".into())));
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = s.active_tab.clone() else {
            panic!("expected active browser");
        };
        assert_eq!(s.browsers[&browser_id].server_id, "peer");
        s.flush_layout();
        let restored = restart();
        assert_eq!(restored.browsers[&browser_id].server_id, "peer");
        assert_eq!(restored.browsers[&browser_id].url, "http://localhost:5173/");
    }

    #[test]
    fn browser_restore_establishes_proxy_for_another_host() {
        let capable: BTreeSet<String> =
            ["networkTunnel".into(), "routedNetworkTunnel".into()].into();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = || {
            let mut s = State::default();
            let mut rows = s.workspaces.clone();
            let (commands, _received) = std::sync::mpsc::channel();
            s.live_mode = true;
            s.bridge_commands = Some(commands);
            s.connection = ConnectionStatus::Connected {
                endpoint: "manager".into(),
            };
            s.browser_proxy_connect_listen =
                Some(crate::bridge::ConnectListen::new("http://127.0.0.1:6767"));
            s.browser_proxy_home = Some(std::env::temp_dir());
            crate::state::apply_server_info(
                &mut s,
                ServerInfoView {
                    server_id: "manager".into(),
                    features: capable.clone(),
                    ..Default::default()
                },
                ServerInfoRole::Manager,
            );
            s.connected_hosts = vec![
                serde_json::from_value(serde_json::json!({
                    "registrationId": "reg-peer", "serverId": "peer", "label": "peer",
                    "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
                    "status": "online", "targetDescription": "remote",
                    "lastOnlineAt": null, "nextRetryAt": null, "error": null
                }))
                .unwrap(),
            ];
            s.remote_host_features
                .insert("peer".into(), capable.clone());
            s.set_layout_store_path(&path);
            s.connect_layout("manager", "local mock endpoint");
            rows[0].server_id = "manager".into();
            s.replace_live_workspaces(rows);
            s
        };
        let mut s = restart();
        assert!(s.open_browser_tab_for_host("peer", Some("http://127.0.0.1:8080/".into())));
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = s.active_tab.clone() else {
            panic!("expected active browser");
        };
        s.flush_layout();
        let restored = restart();
        assert_eq!(restored.browsers[&browser_id].server_id, "peer");
        assert!(restored.browser_proxies.contains_key("peer"));
    }

    #[test]
    fn closing_a_pane_forgets_its_toolbar_density() {
        let mut s = State::default();
        assert!(s.split_pane(PaneDirection::Right));
        assert_eq!(s.selected_workspace_layout().unwrap().focused_pane_id, 1);
        s.set_pane_toolbar_density(A, 1, crate::composer::Density::Compact);

        assert!(s.close_pane());
        assert_eq!(s.pane_toolbar_density(A, 1), None);

        // The next split reuses the freed id; it must not inherit the old density.
        assert!(s.split_pane(PaneDirection::Right));
        assert_eq!(s.selected_workspace_layout().unwrap().focused_pane_id, 1);
        assert_eq!(s.pane_toolbar_density(A, 1), None);
    }

    #[test]
    fn browser_restore_retries_proxy_when_host_features_arrive() {
        let capable: BTreeSet<String> =
            ["networkTunnel".into(), "routedNetworkTunnel".into()].into();
        let mut manager_features = capable.clone();
        manager_features.insert("connectedHosts".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = |ready: bool| {
            let mut s = State::default();
            let mut rows = s.workspaces.clone();
            let (commands, received) = std::sync::mpsc::channel();
            s.live_mode = true;
            s.bridge_commands = Some(commands);
            s.connection = ConnectionStatus::Connected {
                endpoint: "manager".into(),
            };
            s.browser_proxy_connect_listen =
                Some(crate::bridge::ConnectListen::new("http://127.0.0.1:6767"));
            s.browser_proxy_home = Some(std::env::temp_dir());
            crate::state::apply_server_info(
                &mut s,
                ServerInfoView {
                    server_id: "manager".into(),
                    features: manager_features.clone(),
                    ..Default::default()
                },
                ServerInfoRole::Manager,
            );
            if ready {
                s.connected_hosts = vec![
                    serde_json::from_value(serde_json::json!({
                        "registrationId": "reg-peer", "serverId": "peer", "label": "peer",
                        "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
                        "status": "online", "targetDescription": "remote",
                        "lastOnlineAt": null, "nextRetryAt": null, "error": null
                    }))
                    .unwrap(),
                ];
                s.remote_host_features
                    .insert("peer".into(), capable.clone());
            }
            s.set_layout_store_path(&path);
            s.connect_layout("manager", "local mock endpoint");
            rows[0].server_id = "manager".into();
            s.replace_live_workspaces(rows);
            (s, received)
        };
        let (mut s, _received) = restart(true);
        assert!(s.open_browser_tab_for_host("peer", Some("http://127.0.0.1:8080/".into())));
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = s.active_tab.clone() else {
            panic!("expected active browser");
        };
        s.flush_layout();

        // Restoring before the host's features and connection state arrive cannot proxy it yet.
        let (mut restored, received) = restart(false);
        let (events, incoming) = std::sync::mpsc::channel();
        restored.bridge_events = Some(incoming);
        restored.browser_webview_available = true;
        assert_eq!(restored.browsers[&browser_id].server_id, "peer");
        assert!(!restored.browser_proxies.contains_key("peer"));
        assert!(restored.pending_browser_proxy_hosts.contains("peer"));
        let mut rt = rune::Runtime::new(
            restored,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let tabs = crate::browser_tabs::tab_views(&rt);
        assert_eq!(tabs.len(), 1);
        assert_eq!(
            tabs[0].rect, None,
            "the pending tab does not get a live viewport that would load locally"
        );

        // Once the host comes online the window asks for its handshake, and the reply's
        // features let the retry establish the proxy.
        events
            .send(crate::bridge::BridgeEvent::ConnectedHosts {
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
            })
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        let requested: Vec<_> = received
            .try_iter()
            .filter_map(|command| match command {
                crate::bridge::BridgeCommand::FetchRemoteSettings { server_id } => Some(server_id),
                _ => None,
            })
            .collect();
        assert_eq!(requested, ["peer"]);
        assert!(!rt.state.browser_proxies.contains_key("peer"));
        events
            .send(crate::bridge::BridgeEvent::RemoteSettings {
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
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.browser_proxies.contains_key("peer"));
        assert!(!rt.state.pending_browser_proxy_hosts.contains("peer"));
        assert!(
            crate::browser_tabs::tab_views(&rt)[0].rect.is_some(),
            "the tab loads once its host's proxy is established"
        );
    }

    #[test]
    fn browser_old_layout_falls_back_to_workspace_host() {
        fn strip_server_ids(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.remove("server_id");
                    for value in map.values_mut() {
                        strip_server_ids(value);
                    }
                }
                serde_json::Value::Array(items) => {
                    for value in items {
                        strip_server_ids(value);
                    }
                }
                _ => (),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = || {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local mock endpoint");
            let mut rows = s.workspaces.clone();
            rows[0].server_id = "owner".into();
            s.replace_live_workspaces(rows);
            s
        };
        let mut s = restart();
        assert!(s.open_browser_tab_for_host("peer", Some("http://localhost:5173/".into())));
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = s.active_tab.clone() else {
            panic!("expected active browser");
        };
        s.flush_layout();
        let mut layout: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        strip_server_ids(&mut layout);
        fs::write(&path, serde_json::to_string(&layout).unwrap()).unwrap();

        let restored = restart();
        assert_eq!(restored.browsers[&browser_id].server_id, "owner");
    }

    #[test]
    fn browser_numeric_id_migrates_once_preserving_selection_order_and_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = || {
            let mut state = State::default();
            state.set_layout_store_path(&path);
            state.connect_layout("srv", "local mock endpoint");
            state.replace_live_workspaces(state.workspaces.clone());
            state
        };
        let mut state = restart();
        state.open_browser_tab(Some("https://example.org/".into()));
        let old_id = state.browsers.keys().next().unwrap().clone();
        let position = state.selected_workspace_tabs().len() - 1;
        state.flush_layout();
        let old_layout = fs::read_to_string(&path).unwrap().replace(&old_id, "1");
        fs::write(&path, old_layout).unwrap();

        let mut restored = restart();
        let ActiveTab::Other(WorkspaceTab::Browser { browser_id }) = &restored.active_tab else {
            panic!("expected selected browser");
        };
        assert_eq!(browser_id.len(), 36);
        assert_eq!(restored.browsers[browser_id].url, "https://example.org/");
        assert_eq!(
            restored.selected_workspace_tabs()[position],
            restored.active_slot().unwrap()
        );
        restored.flush_layout();
        assert_eq!(restart().active_tab, restored.active_tab);
    }

    #[test]
    fn version_one_layout_without_browser_tabs_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        fs::write(
            &path,
            r#"{
            "version":1, "last_workspace":null, "focus_mode":false,
            "workspaces":{"srv:ws-paseo":{
                "order":[{"plugin_id":"p","panel_id":"panel"},"agent-review","agent-claude"],
                "selected":"agent-review"
            }}
        }"#,
        )
        .unwrap();
        let mut s = State::default();
        s.set_layout_store_path(&path);
        s.connect_layout("srv", "local mock endpoint");
        s.replace_live_workspaces(s.workspaces.clone());
        assert_eq!(s.selected_agent, "agent-review");
        assert!(matches!(
            s.selected_workspace_tabs()[0],
            WorkspaceTabSlot::Other(WorkspaceTab::PluginPanel { .. })
        ));
        assert!(s.browsers.is_empty());
        s.flush_layout();
        let saved = Document::load(&path);
        assert_eq!(saved.version, 2);
        let layout = &saved.workspaces["srv:ws-paseo"];
        let SplitNode::Pane(pane) = &layout.root else {
            panic!()
        };
        assert_eq!(layout.focused_pane_id, pane.id);
        assert_eq!(
            pane.selected.as_ref().unwrap().slot(),
            Agent("agent-review".into())
        );
    }

    #[test]
    fn version_two_restores_nested_panes_and_prunes_transient_and_stale_leaves() {
        use PaneDirection::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let restart = |stale| {
            let mut s = State::default();
            let mut rows = s.workspaces.clone();
            if stale {
                rows[0].agents.retain(|a| a.id != "agent-claude");
            }
            s.set_layout_store_path(&path);
            s.connect_layout("srv", "local");
            s.replace_live_workspaces(rows);
            s
        };
        let mut s = restart(false);
        s.split_pane(Right);
        s.focus_adjacent_pane(Left);
        s.move_active_tab_to_adjacent_pane(Right);
        s.split_pane(Down);
        let panel_pane = s.workspace_tabs[A].focused_pane_id;
        open_plugin_panel_tab(&mut s, "p", "panel");
        let panel = s.active_tab.clone();
        s.open_browser_tab(Some("https://example.org/".into()));
        assert!(s.move_workspace_tab(A, 2, 0));
        let SplitNode::Group { id, .. } = s.workspace_tabs[A].root else {
            panic!()
        };
        assert!(s.resize_split(id, &[3., 2.]));
        s.split_pane(Right);
        s.workspace_tabs
            .get_mut(A)
            .unwrap()
            .focused_mut()
            .slots
            .push(PendingAgent("pending".into()));
        s.flush_layout();
        let json = fs::read_to_string(&path).unwrap();
        assert!(!json.contains("pending"));
        assert!(!json.contains("NewAgent"));
        let mut restored = restart(false);
        assert_eq!(restored.workspace_tabs[A].panes().count(), 3);
        assert_eq!(restored.workspace_tabs[A].focused_pane_id, panel_pane);
        assert_eq!(restored.browsers.len(), 1);
        assert!(matches!(
            restored.active_tab,
            ActiveTab::Other(WorkspaceTab::Browser { .. })
        ));
        assert_eq!(restored.selected_workspace_tabs().len(), 2);
        assert!(restored.select_workspace_tab_at(1));
        assert_eq!(restored.active_tab, panel);
        assert_eq!(
            restored.visible_agent_ids().collect::<Vec<_>>(),
            ["agent-review", "agent-claude"]
        );
        let SplitNode::Group { sizes, .. } = &restored.workspace_tabs[A].root else {
            panic!()
        };
        assert_eq!(sizes, &[0.6, 0.4]);
        restored.flush_layout();
        let stale = restart(true);
        assert_eq!(stale.workspace_tabs[A].panes().count(), 2);
        assert_eq!(stale.active_tab, panel);
        assert_eq!(
            stale.visible_agent_ids().collect::<Vec<_>>(),
            ["agent-review"]
        );
    }

    #[test]
    fn saved_workspaces_show_with_their_layout_until_the_host_lists_its_own() {
        use crate::timeline_cache::{self, SavedTimeline};
        use PaneDirection::Right;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let mut s = State::default();
        let listed = s.workspaces.clone();
        let (last, first) = (listed[1].id.clone(), listed[0].id.clone());
        s.set_layout_store_path(&path);
        s.connect_layout("srv", "local");
        s.replace_live_workspaces(listed.clone());
        for id in [&first, &last] {
            select_workspace(&mut s, id);
            s.split_pane(Right);
            s.open_browser_tab(Some("https://example.org/".into()));
        }
        select_agent(&mut s, &first, "agent-claude");
        s.flush_layout();
        let before = fs::read(&path).unwrap();
        let rows = s.agent_by_id("agent-claude").unwrap().timeline.clone();
        let mut row = rows[0].clone();
        row.position = Some(Box::new(crate::timeline::TimelinePosition {
            epoch: "a".into(),
            seq: 7,
            seq_end: 7,
            covers: Vec::new(),
        }));
        let start = paseo_protocol::AgentTimelineCursor {
            epoch: "a".into(),
            seq: 7,
        };
        let timelines = timeline_cache::directory(dir.path(), "srv");
        let saved = SavedTimeline::new("agent-claude", &[row], &start, true);
        timeline_cache::save(&timelines, &saved);

        let mut s = State::default();
        s.enter_live_mode();
        s.set_layout_store_path(&path);
        let bare = |own: &Workspace| {
            let mut own = own.clone();
            own.agents.iter_mut().for_each(|a| a.timeline.clear());
            own
        };
        let cached = vec![bare(&listed[0])];
        s.show_saved_directory("srv", timelines.clone(), cached, Vec::new());
        assert_eq!(s.selected_agent, "agent-claude");
        assert_eq!(s.workspace_tabs[&first].panes().count(), 2);
        assert!(s.poll_saved_directory());
        assert!(!s.poll_saved_directory(), "each file is read once");
        assert_eq!(s.selected_agent().unwrap().timeline.len(), 1);
        // The layout of a workspace that the saved list lacks is not lost.
        s.split_pane(Right);
        s.flush_layout();
        assert_eq!(fs::read(&path).unwrap(), before);

        s.connect_layout("srv", "local");
        let info = |id: &str| ServerInfoView {
            server_id: id.into(),
            ..Default::default()
        };
        crate::state::apply_server_info(&mut s, info("srv"), ServerInfoRole::Manager);
        s.replace_live_workspaces(listed.iter().map(bare).collect());
        assert!(s.saved_directory.is_none());
        assert_eq!(s.agent_by_id("agent-claude").unwrap().timeline.len(), 1);
        assert_eq!(s.workspace_tabs[&first].panes().count(), 3);
        assert_eq!(s.workspace_tabs[&last].panes().count(), 2);
        s.flush_layout();
        assert_ne!(fs::read(&path).unwrap(), before);

        // What the host listed is never replaced with what was saved.
        let cached = vec![bare(&listed[0])];
        s.show_saved_directory("srv", timelines.clone(), cached.clone(), Vec::new());
        assert_eq!(s.workspaces.len(), listed.len());

        // Another daemon answers at the same place.
        let mut s = State::default();
        s.enter_live_mode();
        s.show_saved_directory("srv", timelines, cached, Vec::new());
        crate::state::apply_server_info(&mut s, info("other"), ServerInfoRole::Manager);
        assert!(s.workspaces.is_empty() && s.saved_directory.is_none());
    }

    #[test]
    fn layout_waits_for_handshake_and_prefers_server_id_across_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        seed(&path);
        let mut s = State::default();
        s.set_layout_store_path(&path);
        let original = fs::read(&path).unwrap();
        s.replace_live_workspaces(s.workspaces.clone());
        s.flush_layout();
        assert_eq!(s.selected_workspace, A);
        assert!(!s.focus_mode());
        assert_eq!(fs::read(&path).unwrap(), original);

        // The endpoint has a saved layout, but this server has none yet.
        s.connect_layout("srv-1", "local mock endpoint");
        s.replace_live_workspaces(s.workspaces.clone());
        assert_eq!(s.selected_workspace, A);
        assert!(s.focus_mode());
        select_agent(&mut s, A, "agent-review");
        s.flush_layout();
        let saved = Document::load(&path);
        assert!(
            saved
                .workspaces
                .contains_key("local mock endpoint:ws-paseo")
        );
        assert!(saved.workspaces.contains_key("srv-1:ws-paseo"));

        let mut restarted = State::default();
        restarted.set_layout_store_path(&path);
        restarted.connect_layout("srv-1", "new endpoint");
        restarted.replace_live_workspaces(restarted.workspaces.clone());
        assert_eq!(restarted.selected_agent, "agent-review");
    }

    #[test]
    fn round_trip_after_empty_startup_and_prune_stale_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        seed(&path);
        let mut s = State::default();
        let mut rows = s.workspaces.clone();
        s.set_layout_store_path(&path);
        s.connect_layout("", "local mock endpoint");
        assert!(s.focus_mode());
        s.replace_live_workspaces(vec![]);
        s.flush_layout();
        s.replace_live_workspaces(rows.clone());
        assert_eq!(s.selected_workspace, B);
        assert!(matches!(
            s.active_tab,
            ActiveTab::Other(WorkspaceTab::PluginPanel { .. })
        ));
        assert!(
            !s.selected_workspace_tabs()
                .iter()
                .any(|t| matches!(t, WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { .. })))
        );
        select_workspace(&mut s, A);
        assert_eq!(s.selected_agent, "agent-review");
        assert_eq!(s.selected_workspace_tabs()[0], Agent("agent-review".into()));
        rows[0].agents.retain(|a| a.id != "agent-review");
        let mut restarted = State::default();
        restarted.set_layout_store_path(&path);
        restarted.connect_layout("", "local mock endpoint");
        restarted.replace_live_workspaces(rows);
        select_workspace(&mut restarted, A);
        assert_eq!(restarted.selected_agent, "agent-claude");
        restarted.flush_layout();
        assert!(!fs::read_to_string(path).unwrap().contains("agent-review"));
    }

    #[test]
    fn unchanged_snapshot_does_not_rewrite_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        let mut s = State::default();
        s.set_layout_store_path(&path);
        s.connect_layout("", "local mock endpoint");
        s.replace_live_workspaces(s.workspaces.clone());
        s.flush_layout();
        let original = fs::read_to_string(&path).unwrap();
        let formatted = format!("{original}\n");
        fs::write(&path, &formatted).unwrap();
        s.replace_live_workspaces(s.workspaces.clone());
        s.flush_layout();
        assert_eq!(fs::read_to_string(path).unwrap(), formatted);
    }

    #[test]
    fn explicit_choice_beats_startup_and_invalid_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        seed(&path);
        let mut s = State::default();
        s.set_layout_store_path(&path);
        select_workspace(&mut s, A);
        s.toggle_focus_mode();
        s.toggle_focus_mode();
        s.connect_layout("", "local mock endpoint");
        assert!(!s.focus_mode());
        s.replace_live_workspaces(s.workspaces.clone());
        assert_eq!(s.selected_workspace, A);
        let mut future = Document::load(&path);
        future.version = 3;
        future.save(&path).unwrap();
        s.set_layout_store_path(&path);
        s.connect_layout("", "local mock endpoint");
        assert!(!s.focus_mode());
        fs::write(&path, "{").unwrap();
        s.set_layout_store_path(&path);
        s.connect_layout("", "local mock endpoint");
        assert!(!s.focus_mode());
        assert_eq!(fs::read_to_string(path).unwrap(), "{");
    }

    #[test]
    fn host_switch_before_directory_does_not_erase_previous_host_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-layout.json");
        seed(&path);
        let before = Document::load(&path);
        let mut s = State::default();
        s.set_layout_store_path(&path);
        s.connect_layout("", "local mock endpoint");
        s.replace_live_workspaces(s.workspaces.clone());

        select_host(&mut s, "peer");
        assert!(!s.directory_loaded);
        s.flush_layout();

        let after = Document::load(&path);
        assert!(after == before);
        assert!(
            after
                .workspaces
                .contains_key("local mock endpoint:ws-paseo")
        );
    }
}
