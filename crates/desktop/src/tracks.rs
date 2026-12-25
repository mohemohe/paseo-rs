//! Composer tracks are connection-scoped. Only provider children with a tab own a stream.
use crate::{
    State,
    bridge::{BridgeCommand, TrackCommand, TrackEvent},
    composer::{ControlsView, controls_view_for_agent, controls_view_for_remote, format_tokens},
    i18n::{Lang, tr},
    preferences::OpenSource,
    sidebar_model::StatusBucket,
    state::{
        AgentSession, AgentStatus, Page, RemoteAgentView, ShellMenu, TimelineEntry, TimelineKind,
        Workspace, WorkspaceTab, WorkspaceTabSlot, open_workspace_tab, select_agent,
    },
    timeline,
};
use paseo_protocol::{
    AgentBackgroundWorkItem, AgentTimelineCursor, ProviderSubagentDescriptor,
    ProviderSubagentStatus,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The model, effort and mode an agent runs with, once it has a model.
fn control_facts(agent: &AgentSession, view: Option<ControlsView>) -> Option<Vec<String>> {
    let config = &agent.config;
    config.runtime_model.as_ref().or(config.model.as_ref())?;
    let view = view?;
    let mut facts = vec![view.model_label.clone()];
    facts.extend(view.thinking_label());
    facts.extend(view.mode_label());
    Some(facts)
}

fn agent_facts_line(agent: &AgentSession, view: Option<ControlsView>) -> Option<String> {
    let mut facts = control_facts(agent, view)?;
    if let Some(usage) = agent.config.usage.filter(|usage| usage.max_tokens > 0) {
        let share = usage.used_tokens as f64 / usage.max_tokens as f64 * 100.0;
        let [used, max] = [usage.used_tokens, usage.max_tokens].map(format_tokens);
        facts.push(format!("{used} / {max} tokens ({:.0}%)", share.min(100.0)));
    }
    Some(facts.join(" · "))
}

#[derive(Default)]
pub(crate) struct Features {
    provider: bool,
    background: bool,
    pub timeline: bool,
    /// Children name the subagent that started them.
    nesting: bool,
    pub stop: bool,
    pub detach: bool,
}

#[derive(Default)]
struct Parent {
    providers: Vec<ProviderSubagentDescriptor>,
    work: Option<Vec<AgentBackgroundWorkItem>>,
    work_error: Option<String>,
    // A present key with no error means the request is in flight.
    stops: HashMap<String, Option<String>>,
    detaches: HashMap<String, Option<String>>,
    /// Finished provider children archived from the list. The provider keeps their record.
    dismissed: HashSet<String>,
    archive: Option<ArchiveFinished>,
}

impl Parent {
    /// A child that runs again comes back to the list it was archived from.
    fn show_running(&mut self, row: &ProviderSubagentDescriptor) {
        if row.status == ProviderSubagentStatus::Running {
            self.dismissed.remove(&row.id);
        }
    }
}

/// A bulk archive of finished subagents (upstream `ArchiveFinishedStatus`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ArchiveFinished {
    pub total: usize,
    pub failed: usize,
    pending: HashSet<String>,
}

impl ArchiveFinished {
    pub(crate) fn running(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn completed(&self) -> usize {
        self.total - self.pending.len()
    }
}

#[derive(Default)]
pub(crate) struct Tracks {
    pub features: Features,
    parents: HashMap<String, Parent>,
    /// The provider children with a tab, by parent and id. One is read once its tab shows.
    children: BTreeMap<(String, String), ChildTimeline>,
    /// Subagents being archived, hidden until the daemon answers.
    archiving: HashSet<String>,
    /// The agent of the pane being drawn, while that is not the selected one.
    drawn: std::cell::RefCell<Option<String>>,
}

#[derive(Clone)]
pub(crate) struct ChildRow {
    pub id: String,
    pub title: String,
    pub status: &'static str,
    pub provider: bool,
    pub subtitle: Option<String>,
    /// The provider whose icon the row shows.
    pub icon: String,
    /// Upstream `isFinishedSubagent`: nothing of it runs, so it can be archived.
    pub finished: bool,
}

impl ChildRow {
    /// Upstream `deriveSubagentStatusBucket`: what the child is doing, not whether anyone read it.
    pub(crate) fn bucket(&self) -> StatusBucket {
        match self.status {
            "running" => StatusBucket::Running,
            "waiting" => StatusBucket::Waiting,
            "failed" => StatusBucket::Failed,
            _ => StatusBucket::Done,
        }
    }
}

#[derive(Default)]
pub(crate) struct ChildTimeline {
    pub id: String,
    pub title: String,
    pub status: &'static str,
    pub entries: Vec<TimelineEntry>,
    pub loading: bool,
    pub error: Option<String>,
    pub has_older: bool,
    first: Option<AgentTimelineCursor>,
    epoch: Option<String>,
    last: Option<u64>,
    before: Option<AgentTimelineCursor>,
    // Pushes may arrive before the initial tail response.
    buffered: Vec<(String, u64, TimelineEntry)>,
}

// Keep the raw statuses for progress tracking and child timeline matching.
pub(crate) fn status_label(lang: Lang, status: &'static str) -> &'static str {
    match status {
        "running" => tr(lang, "実行中"),
        "completed" => tr(lang, "完了済み"),
        "failed" => tr(lang, "失敗"),
        "canceled" => tr(lang, "キャンセル済み"),
        "waiting" => tr(lang, "待機"),
        _ => status,
    }
}

fn provider_row(lang: Lang, row: &ProviderSubagentDescriptor) -> ChildRow {
    fn label(value: &Option<String>) -> Option<&str> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("new agent"))
    }

    let description = label(&row.description);
    let title = label(&row.title);
    ChildRow {
        id: row.id.clone(),
        title: description
            .or(title)
            .unwrap_or_else(|| tr(lang, "Claude サブエージェント"))
            .into(),
        subtitle: label(&row.subtitle)
            .or(description.and(title))
            .map(str::to_owned),
        status: match row.status {
            ProviderSubagentStatus::Running => "running",
            ProviderSubagentStatus::Completed => "completed",
            ProviderSubagentStatus::Failed => "failed",
            ProviderSubagentStatus::Canceled => "canceled",
        },
        provider: true,
        icon: row.provider.clone(),
        finished: row.status != ProviderSubagentStatus::Running,
    }
}

/// The parent and id of a provider child's tab.
fn child_key(slot: &WorkspaceTabSlot) -> Option<(String, String)> {
    match slot {
        WorkspaceTabSlot::Other(WorkspaceTab::ProviderSubagent { parent, id }) => {
            Some((parent.clone(), id.clone()))
        }
        _ => None,
    }
}

impl State {
    pub(crate) fn clear_tracks(&mut self) {
        // A provider child archived from the list stays out of it after a reconnect.
        let parents = std::mem::take(&mut self.tracks.parents)
            .into_iter()
            .filter(|(_, parent)| !parent.dismissed.is_empty())
            .map(|(id, parent)| {
                let kept = Parent {
                    dismissed: parent.dismissed,
                    ..Parent::default()
                };
                (id, kept)
            })
            .collect();
        self.tracks = Tracks {
            parents,
            ..Tracks::default()
        };
        self.reconcile_track_menu();
    }

    pub(crate) fn reconcile_track_menu(&mut self) {
        match self.open_menu {
            Some(ShellMenu::Subagents)
                if self.track_rows().is_empty() && self.archive_finished().is_none() =>
            {
                self.open_menu = None;
            }
            Some(ShellMenu::NestedSubagents(pane))
                if !self.shown_child(pane).is_some_and(|(parent, id)| {
                    self.nested_rows(&parent, &id).next().is_some()
                }) =>
            {
                self.open_menu = None;
            }
            Some(ShellMenu::Tasks) if self.agent_tasks().is_empty() => self.open_menu = None,
            Some(ShellMenu::Heartbeats) if self.agent_heartbeats().is_empty() => {
                self.open_menu = None;
            }
            Some(ShellMenu::BackgroundWork) if self.work_count() == 0 => self.open_menu = None,
            _ => {}
        }
    }

    /// Runs `draw` with the tracks of `agent`, whose pane has no focus.
    pub(crate) fn with_tracks_of<T>(&self, agent: &str, draw: impl FnOnce() -> T) -> T {
        self.tracks.drawn.replace(Some(agent.to_owned()));
        let result = draw();
        self.tracks.drawn.replace(None);
        result
    }

    /// The agent whose tracks are read: the selected one, but for [`Self::with_tracks_of`].
    pub(crate) fn tracked_agent(&self) -> Option<&AgentSession> {
        let drawn = self.tracks.drawn.borrow();
        let Some(id) = &*drawn else {
            return self.selected_agent();
        };
        let mut agents = self.selected_workspace()?.agents.iter();
        agents.find(|agent| agent.id == *id)
    }

    fn send_track(&self, command: TrackCommand) -> bool {
        self.bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(BridgeCommand::Track(command)).is_ok())
    }

    pub(crate) fn refresh_tracks(&mut self) {
        self.sync_children();
        if self.tracks.features.provider {
            let selected = self.selected_agent().map(|agent| agent.id.as_str());
            let mut agents: Vec<_> = selected
                .into_iter()
                .chain(self.visible_agent_ids())
                .collect();
            agents.sort_unstable();
            agents.dedup();
            for agent in agents {
                self.send_track(TrackCommand::List(agent.to_owned()));
            }
        }
        self.refresh_work();
    }

    pub(crate) fn refresh_work(&mut self) {
        if self.tracks.features.background
            && let Some(agent) = self.selected_agent()
        {
            let parent = agent.id.clone();
            self.send_track(TrackCommand::Background(parent.clone()));
            self.tracks.parents.entry(parent).or_default().work_error = None;
        }
    }

    pub(crate) fn track_rows(&self) -> Vec<ChildRow> {
        let Some(parent) = self
            .tracked_agent()
            .filter(|_| self.tracks.features.provider)
        else {
            return vec![];
        };
        let providers = self.provider_rows(&parent.id, None);
        let local = self
            .visible_workspaces()
            .flat_map(|w| w.agents.iter().map(move |a| (w, a)))
            .filter(|(_, a)| self.sidebar_layout.show_background || !a.background)
            .filter(|(_, a)| a.parent_agent_id.as_ref() == Some(&parent.id))
            .filter(|(_, a)| !self.tracks.archiving.contains(&a.id))
            .map(|(w, a)| ChildRow {
                id: a.id.clone(),
                title: a.title.clone(),
                provider: false,
                subtitle: self.child_facts(w, a),
                icon: a.config.provider.clone(),
                finished: !a.turn_running() && a.waiting_on == 0 && a.background_count == 0,
                status: if a.status == AgentStatus::Error {
                    "failed"
                } else if a.turn_running() {
                    "running"
                } else if a.waiting_on > 0 {
                    "waiting"
                } else {
                    "completed"
                },
            });
        providers.chain(local).collect()
    }

    /// The provider children that `owner` started, or the agent itself. A daemon that does not
    /// tell them apart lists them all under the agent.
    fn provider_rows(&self, parent: &str, owner: Option<&str>) -> impl Iterator<Item = ChildRow> {
        let nesting = self.tracks.features.nesting;
        self.tracks
            .parents
            .get(parent)
            .into_iter()
            .flat_map(|p| {
                p.providers
                    .iter()
                    .filter(|row| !p.dismissed.contains(&row.id))
            })
            .filter(move |row| !nesting || row.parent_subagent_id.as_deref() == owner)
            .map(|row| provider_row(self.settings.lang(), row))
    }

    /// The children of a provider subagent (upstream `providerParentSubagentId`).
    pub(crate) fn nested_rows(&self, parent: &str, id: &str) -> impl Iterator<Item = ChildRow> {
        self.provider_rows(parent, Some(id))
            .filter(|_| self.tracks.features.nesting)
    }

    /// Takes the finished children of a provider subagent off its list.
    pub(crate) fn archive_nested_children(&mut self, parent: &str, id: &str) {
        let finished: Vec<_> = self
            .nested_rows(parent, id)
            .filter(|row| row.finished)
            .map(|row| row.id)
            .collect();
        let entry = self.tracks.parents.entry(parent.to_owned()).or_default();
        entry.dismissed.extend(finished);
        self.reconcile_track_menu();
    }

    /// The model, effort and mode a child runs with, after the workspace it runs in when that is
    /// not its parent's.
    fn child_facts(&self, workspace: &Workspace, agent: &AgentSession) -> Option<String> {
        let mut facts = Vec::new();
        if workspace.id != self.selected_workspace {
            facts.push(workspace.name.clone());
        }
        let view = controls_view_for_agent(self, &agent.id);
        facts.extend(control_facts(agent, view).into_iter().flatten());
        (!facts.is_empty()).then(|| facts.join(" · "))
    }

    /// What the composer's controls and context meter would show, as one line, for an agent
    /// shown without its composer (upstream `buildAgentFactsLine`).
    pub(crate) fn agent_facts_line(&self, agent: &AgentSession) -> Option<String> {
        agent_facts_line(agent, controls_view_for_agent(self, &agent.id))
    }

    /// [`Self::agent_facts_line`] of an agent on another host.
    pub(crate) fn remote_facts_line(&self, view: &RemoteAgentView) -> Option<String> {
        let controls = controls_view_for_remote(self, &view.server_id, &view.agent_id);
        agent_facts_line(&view.session, controls)
    }

    /// The parent of the agent, while it is listed.
    pub(crate) fn parent_agent(&self) -> Option<(&Workspace, &AgentSession)> {
        let id = self.tracked_agent()?.parent_agent_id.as_ref()?;
        self.visible_workspaces()
            .flat_map(|w| w.agents.iter().map(move |a| (w, a)))
            .find(|(_, a)| a.id == *id)
    }

    /// The agent's latest task list, also of the open agent of another host.
    pub(crate) fn agent_tasks(&self) -> &[paseo_protocol::TodoItem] {
        let remote = self.remote_agent.as_ref().map(|view| &view.session);
        remote
            .or_else(|| self.tracked_agent())
            .and_then(|agent| {
                agent
                    .timeline
                    .iter()
                    .rev()
                    .find(|row| row.kind == TimelineKind::Todo)
            })
            .map_or(&[], |row| row.todos.as_slice())
    }

    pub(crate) fn archive_finished(&self) -> Option<&ArchiveFinished> {
        self.track_parent()?.archive.as_ref()
    }

    pub(crate) fn archive_child(&mut self, id: &str) {
        if self.tracks.archiving.contains(id)
            || !self.bridge_commands.as_ref().is_some_and(|tx| {
                tx.send(BridgeCommand::ArchiveAgents(vec![id.into()]))
                    .is_ok()
            })
        {
            return;
        }
        self.tracks.archiving.insert(id.into());
        self.reconcile_track_menu();
    }

    /// Archives every finished child: provider rows leave the list, agents are archived one by
    /// one. The count of failures stays on the action until it is retried.
    pub(crate) fn archive_finished_children(&mut self) {
        if self
            .archive_finished()
            .is_some_and(ArchiveFinished::running)
        {
            return;
        }
        let rows: Vec<_> = self
            .track_rows()
            .into_iter()
            .filter(|row| row.finished)
            .collect();
        let (provider, local): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.provider);
        let ids: Vec<String> = local.into_iter().map(|row| row.id).collect();
        let sent = ids.is_empty()
            || self
                .bridge_commands
                .as_ref()
                .is_some_and(|tx| tx.send(BridgeCommand::ArchiveAgents(ids.clone())).is_ok());
        let total = provider.len() + ids.len();
        let parent = self.selected_agent.clone();
        let entry = self.tracks.parents.entry(parent).or_default();
        entry
            .dismissed
            .extend(provider.into_iter().map(|row| row.id));
        entry.archive = (!ids.is_empty()).then(|| ArchiveFinished {
            total,
            failed: if sent { 0 } else { ids.len() },
            pending: if sent {
                ids.iter().cloned().collect()
            } else {
                HashSet::new()
            },
        });
        if sent {
            self.tracks.archiving.extend(ids);
        }
        self.reconcile_track_menu();
    }

    /// The daemon answered one `ArchiveAgents` entry. A failed child returns to the list.
    pub(crate) fn finish_child_archive(&mut self, id: &str, error: Option<&str>) {
        if !self.tracks.archiving.remove(id) {
            return;
        }
        let mut bulk = false;
        for parent in self.tracks.parents.values_mut() {
            let Some(archive) = &mut parent.archive else {
                continue;
            };
            if archive.pending.remove(id) {
                bulk = true;
                archive.failed += usize::from(error.is_some());
                if archive.pending.is_empty() {
                    archive.total = archive.failed;
                    if archive.failed == 0 {
                        parent.archive = None;
                    }
                }
            }
        }
        match error {
            Some(error) if !bulk => crate::sidebar_archive::toast(self, error),
            Some(_) => {}
            None => {
                for workspace in &mut self.workspaces {
                    workspace.agents.retain(|agent| agent.id != id);
                }
                if self.live_mode {
                    self.archived_until_removed.insert(id.to_owned());
                }
            }
        }
        self.reconcile_track_menu();
    }

    fn track_parent(&self) -> Option<&Parent> {
        self.tracks.parents.get(&self.tracked_agent()?.id)
    }

    pub(crate) fn work_items(&self) -> &[AgentBackgroundWorkItem] {
        self.track_parent()
            .and_then(|p| p.work.as_deref())
            .unwrap_or_default()
    }

    pub(crate) fn work_count(&self) -> usize {
        if !self.tracks.features.background {
            return 0;
        }
        self.track_parent()
            .and_then(|p| p.work.as_ref())
            .map_or_else(
                || self.tracked_agent().map_or(0, |a| a.background_count),
                Vec::len,
            )
    }

    pub(crate) fn work_error(&self) -> Option<&str> {
        self.track_parent()?.work_error.as_deref()
    }

    fn operation(&self, id: &str, stop: bool) -> Option<&Option<String>> {
        let parent = self.track_parent()?;
        if stop {
            parent.stops.get(id)
        } else {
            parent.detaches.get(id)
        }
    }

    pub(crate) fn track_pending(&self, id: &str, stop: bool) -> bool {
        matches!(self.operation(id, stop), Some(None))
    }

    pub(crate) fn track_error(&self, id: &str, stop: bool) -> Option<&str> {
        self.operation(id, stop)?.as_deref()
    }

    pub(crate) fn detach_child(&mut self, id: &str) {
        if !self.tracks.features.detach
            || self.track_pending(id, false)
            || !self.track_rows().iter().any(|r| !r.provider && r.id == id)
        {
            return;
        }
        let parent = self.selected_agent.clone();
        if self.send_track(TrackCommand::Detach {
            parent: parent.clone(),
            child: id.into(),
        }) {
            self.tracks
                .parents
                .entry(parent)
                .or_default()
                .detaches
                .insert(id.into(), None);
        }
    }

    pub(crate) fn stop_work(&mut self, item: &AgentBackgroundWorkItem) {
        if !self.tracks.features.stop
            || item.can_stop != Some(true)
            || self.track_pending(&item.id, true)
            || !self.work_items().contains(item)
        {
            return;
        }
        let Some(token) = item.stop_token.clone() else {
            return;
        };
        let parent = self.selected_agent.clone();
        if self.send_track(TrackCommand::Stop {
            parent: parent.clone(),
            item: item.id.clone(),
            token,
        }) {
            self.tracks
                .parents
                .entry(parent)
                .or_default()
                .stops
                .insert(item.id.clone(), None);
        }
    }

    pub(crate) fn open_child(&mut self, row: &ChildRow) {
        self.open_menu = None;
        if !row.provider {
            let (workspace, parent) = (self.selected_workspace.clone(), self.active_slot());
            let here = |ws: &Workspace| ws.agents.iter().any(|agent| agent.id == row.id);
            // A subagent of another workspace opens among that workspace's tabs.
            if self.opens_beside(OpenSource::Subagents)
                && !self.pending_archives.contains_key(&row.id)
                && self.selected_workspace().is_some_and(here)
            {
                self.focus_side_pane_for(&WorkspaceTabSlot::Agent(row.id.clone()));
            }
            self.open_listed_agent(&row.id);
            self.remember_parent_tab(&workspace, parent);
        } else if self.tracks.features.timeline {
            let (workspace, parent) = (self.selected_workspace.clone(), self.active_slot());
            let tab = WorkspaceTab::ProviderSubagent {
                parent: self.selected_agent.clone(),
                id: row.id.clone(),
            };
            if self.opens_beside(OpenSource::Subagents) {
                self.focus_side_pane_for(&WorkspaceTabSlot::Other(tab.clone()));
            }
            open_workspace_tab(self, tab);
            self.remember_parent_tab(&workspace, parent);
        }
    }

    /// Opens a child of a provider subagent beside that subagent's own tab.
    pub(crate) fn open_nested_child(&mut self, parent: &str, id: &str) {
        self.open_menu = None;
        let (workspace, opener) = (self.selected_workspace.clone(), self.active_slot());
        let tab = WorkspaceTab::ProviderSubagent {
            parent: parent.into(),
            id: id.into(),
        };
        open_workspace_tab(self, tab);
        self.remember_parent_tab(&workspace, opener);
    }

    /// Opens an agent in whichever workspace lists it.
    pub(crate) fn open_listed_agent(&mut self, id: &str) {
        let workspace = self
            .visible_workspaces()
            .find(|w| w.agents.iter().any(|a| a.id == id))
            .map(|w| w.id.clone());
        if let Some(workspace) = workspace {
            select_agent(self, &workspace, id);
        }
    }

    /// The provider child of a tab, once it is being read.
    pub(crate) fn child_timeline(&self, parent: &str, id: &str) -> Option<&ChildTimeline> {
        self.tracks.children.get(&(parent.into(), id.into()))
    }

    /// The provider child as its parent lists it.
    pub(crate) fn provider_child(&self, parent: &str, id: &str) -> Option<ChildRow> {
        let rows = &self.tracks.parents.get(parent)?.providers;
        let row = rows.iter().find(|row| row.id == id)?;
        Some(provider_row(self.settings.lang(), row))
    }

    /// The parent and id of the provider child that a pane shows.
    fn shown_child(&self, pane: Option<u64>) -> Option<(String, String)> {
        let layout = self.selected_workspace_layout()?;
        let (pane, _) = layout
            .panes()
            .find(|(shown, _)| shown.id == pane.unwrap_or(layout.focused_pane_id))?;
        child_key(pane.selected.as_ref()?)
    }

    /// The provider children whose tabs show.
    pub(crate) fn visible_children(&self) -> impl Iterator<Item = &ChildTimeline> {
        self.selected_workspace_layout()
            .into_iter()
            .flat_map(|layout| layout.panes())
            .filter_map(|(pane, _)| child_key(pane.selected.as_ref()?))
            .filter_map(|key| self.tracks.children.get(&key))
    }

    /// Reads the children whose tabs came into view and forgets those whose tabs are gone.
    pub(crate) fn sync_children(&mut self) {
        let open: BTreeSet<_> = self
            .workspace_tabs
            .values()
            .flat_map(|layout| layout.panes())
            .flat_map(|(pane, _)| pane.slots.iter().filter_map(child_key))
            .collect();
        self.tracks.children.retain(|key, _| open.contains(key));
        if self.page != Page::Workspace || !self.tracks.features.timeline {
            return;
        }
        let shown: Vec<_> = self
            .selected_workspace_layout()
            .into_iter()
            .flat_map(|layout| layout.panes())
            .filter_map(|(pane, _)| child_key(pane.selected.as_ref()?))
            .filter(|key| !self.tracks.children.contains_key(key))
            .collect();
        for key in shown {
            let row = self.provider_child(&key.0, &key.1);
            // The selected agent's children are listed anyway.
            if row.is_none() && key.0 != self.selected_agent {
                self.send_track(TrackCommand::List(key.0.clone()));
            }
            let (title, status) = row.map(|row| (row.title, row.status)).unwrap_or_default();
            self.tracks.children.insert(
                key.clone(),
                ChildTimeline {
                    id: key.1.clone(),
                    title,
                    status,
                    ..Default::default()
                },
            );
            self.fetch_child(&key, None);
        }
    }

    fn update_children(&mut self, parent: &str) {
        let rows: Vec<_> = self
            .tracks
            .children
            .keys()
            .filter(|key| key.0 == parent)
            .map(|key| (key.clone(), self.provider_child(&key.0, &key.1)))
            .collect();
        for (key, row) in rows {
            let child = self.tracks.children.get_mut(&key).unwrap();
            match row {
                Some(row) => (child.title, child.status) = (row.title, row.status),
                // Nothing says that it still runs.
                None => child.status = "",
            }
        }
    }

    pub(crate) fn load_older_child(&mut self, parent: &str, id: &str) {
        if let Some(child) = self
            .child_timeline(parent, id)
            .filter(|c| c.has_older && !c.loading)
        {
            let before = child.first.clone();
            self.fetch_child(&(parent.into(), id.into()), before);
        }
    }

    fn fetch_child(&mut self, key: &(String, String), before: Option<AgentTimelineCursor>) {
        let Some(child) = self.tracks.children.get_mut(key) else {
            return;
        };
        child.loading = true;
        child.before = before.clone();
        child.error = None;
        let command = TrackCommand::Timeline {
            parent: key.0.clone(),
            child: key.1.clone(),
            before,
        };
        if !self.send_track(command) {
            self.tracks.children.remove(key);
        }
    }

    fn append_child(
        &mut self,
        key: &(String, String),
        epoch: String,
        seq: u64,
        entry: TimelineEntry,
    ) {
        let Some(stream) = self.tracks.children.get_mut(key) else {
            return;
        };
        if stream.loading && stream.before.is_none() {
            stream.buffered.push((epoch, seq, entry));
            return;
        }
        if stream.epoch.as_ref() == Some(&epoch) && stream.last.is_some_and(|last| seq <= last) {
            return;
        }
        if stream.epoch.as_ref() != Some(&epoch) || stream.last.is_some_and(|last| seq > last + 1) {
            self.fetch_child(key, None);
            return;
        }
        stream.last = Some(seq);
        timeline::apply_live_row(&mut stream.entries, entry);
    }

    fn finish_track(&mut self, command: TrackCommand, error: Option<String>) {
        match command {
            TrackCommand::Stop { parent, item, .. } => {
                let p = self.tracks.parents.entry(parent.clone()).or_default();
                if error.is_some() {
                    p.stops.insert(item, error);
                } else {
                    p.stops.remove(&item);
                    self.send_track(TrackCommand::Background(parent));
                }
            }
            TrackCommand::Detach { parent, child } => {
                let p = self.tracks.parents.entry(parent).or_default();
                if error.is_some() {
                    p.detaches.insert(child, error);
                } else {
                    p.detaches.remove(&child);
                }
            }
            TrackCommand::Background(parent) => {
                self.tracks.parents.entry(parent).or_default().work_error = error
            }
            TrackCommand::List(_) => {}
            TrackCommand::Timeline {
                parent,
                child,
                before,
            } => {
                if let Some(c) = self
                    .tracks
                    .children
                    .get_mut(&(parent, child))
                    .filter(|c| c.before == before)
                {
                    c.loading = false;
                    c.error = error;
                    c.buffered.clear();
                }
            }
        }
    }

    pub(crate) fn apply_track(&mut self, event: TrackEvent) {
        match event {
            TrackEvent::Features {
                provider,
                background,
                stop,
                detach,
                projected,
                nesting,
            } => {
                self.tracks.features = Features {
                    provider,
                    background,
                    detach,
                    stop: background && stop,
                    timeline: provider && projected,
                    nesting: provider && nesting,
                };
                self.refresh_tracks();
            }
            TrackEvent::Providers { parent, rows } => {
                let entry = self.tracks.parents.entry(parent.clone()).or_default();
                for row in &rows {
                    entry.show_running(row);
                }
                entry.providers = rows;
                self.update_children(&parent);
            }
            TrackEvent::Upsert(row) => {
                let parent = row.parent_agent_id.clone();
                let entry = self.tracks.parents.entry(parent.clone()).or_default();
                entry.show_running(&row);
                let rows = &mut entry.providers;
                if let Some(old) = rows.iter_mut().find(|r| r.id == row.id) {
                    *old = row;
                } else {
                    rows.push(row);
                }
                self.update_children(&parent);
            }
            TrackEvent::Remove { parent, child } => {
                if let Some(p) = self.tracks.parents.get_mut(&parent) {
                    p.providers.retain(|r| r.id != child);
                }
                self.update_children(&parent);
            }
            TrackEvent::Background { parent, mut items } => {
                // Stopping a heartbeat can delete its recurring schedule.
                items.retain(|item| item.kind != "heartbeat");
                let p = self.tracks.parents.entry(parent).or_default();
                p.stops.retain(|id, _| items.iter().any(|i| i.id == *id));
                p.work = Some(items);
                p.work_error = None;
            }
            TrackEvent::Finished { command, error } => self.finish_track(command, error),
            TrackEvent::Live {
                parent,
                child,
                epoch,
                seq,
                entry,
            } => self.append_child(&(parent, child), epoch, seq, *entry),
            TrackEvent::Page {
                parent,
                child,
                before,
                epoch,
                first,
                last,
                has_older,
                reset,
                entries,
            } => {
                let key = (parent, child);
                let Some(c) = self
                    .tracks
                    .children
                    .get_mut(&key)
                    .filter(|c| c.before == before && c.loading)
                else {
                    return;
                };
                if before.is_some() {
                    if reset || c.epoch.as_ref() != Some(&epoch) {
                        self.fetch_child(&key, None);
                        return;
                    }
                } else {
                    c.entries.clear();
                    c.last = last.map(|cursor| cursor.seq);
                    c.epoch = Some(epoch);
                }
                timeline::merge_history(&mut c.entries, entries);
                c.loading = false;
                c.has_older = has_older && first.is_some();
                c.first = first;
                for (epoch, seq, entry) in std::mem::take(&mut c.buffered) {
                    self.append_child(&key, epoch, seq, entry);
                }
            }
        }
        self.reconcile_track_menu();
    }
}
