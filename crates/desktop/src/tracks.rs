//! Composer tracks are connection-scoped. Only the visible provider child owns a stream.
use crate::{
    State,
    bridge::{BridgeCommand, TrackCommand, TrackEvent},
    i18n::{Lang, tr},
    state::{AgentStatus, ShellMenu, TimelineEntry, select_agent},
    timeline,
};
use paseo_protocol::{
    AgentBackgroundWorkItem, AgentTimelineCursor, ProviderSubagentDescriptor,
    ProviderSubagentStatus,
};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Features {
    provider: bool,
    background: bool,
    pub timeline: bool,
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
}

#[derive(Default)]
pub(crate) struct Tracks {
    pub features: Features,
    parents: HashMap<String, Parent>,
    child: Option<ChildTimeline>,
}

#[derive(Clone)]
pub(crate) struct ChildRow {
    pub id: String,
    pub title: String,
    pub status: &'static str,
    pub provider: bool,
    pub subtitle: Option<String>,
}

#[derive(Default)]
pub(crate) struct ChildTimeline {
    parent: String,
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
    }
}

impl State {
    pub(crate) fn clear_tracks(&mut self) {
        self.tracks = Tracks::default();
        self.reconcile_track_menu();
    }

    pub(crate) fn reconcile_track_menu(&mut self) {
        match self.open_menu {
            Some(ShellMenu::Subagents) if self.track_rows().is_empty() => self.open_menu = None,
            Some(ShellMenu::BackgroundWork) if self.work_count() == 0 => self.open_menu = None,
            _ => {}
        }
    }

    fn send_track(&self, command: TrackCommand) -> bool {
        self.bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(BridgeCommand::Track(command)).is_ok())
    }

    pub(crate) fn refresh_tracks(&mut self) {
        let Some(agent) = self.selected_agent() else {
            return;
        };
        if self.tracks.features.provider {
            self.send_track(TrackCommand::List(agent.id.clone()));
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
            .selected_agent()
            .filter(|_| self.tracks.features.provider)
        else {
            return vec![];
        };
        let providers = self
            .tracks
            .parents
            .get(&parent.id)
            .into_iter()
            .flat_map(|p| p.providers.iter())
            .map(|row| provider_row(self.settings.lang(), row));
        let local = self
            .visible_workspaces()
            .flat_map(|w| &w.agents)
            .filter(|a| self.sidebar_layout.show_background || !a.background)
            .filter(|a| a.parent_agent_id.as_ref() == Some(&parent.id))
            .map(|a| ChildRow {
                id: a.id.clone(),
                title: a.title.clone(),
                provider: false,
                subtitle: None,
                status: if a.status == AgentStatus::Error {
                    "failed"
                } else if a.turn_running() {
                    "running"
                } else if a.background_work {
                    "waiting"
                } else {
                    "completed"
                },
            });
        providers.chain(local).collect()
    }

    fn track_parent(&self) -> Option<&Parent> {
        self.tracks.parents.get(&self.selected_agent()?.id)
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
                || self.selected_agent().map_or(0, |a| a.background_count),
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
            let workspace = self
                .visible_workspaces()
                .find(|w| w.agents.iter().any(|a| a.id == row.id))
                .map(|w| w.id.clone());
            if let Some(workspace) = workspace {
                select_agent(self, &workspace, &row.id);
            }
        } else if self.tracks.features.timeline {
            self.tracks.child = Some(ChildTimeline {
                parent: self.selected_agent.clone(),
                id: row.id.clone(),
                title: row.title.clone(),
                status: row.status,
                ..Default::default()
            });
            self.fetch_child(None);
        }
    }

    pub(crate) fn child_timeline(&self) -> Option<&ChildTimeline> {
        self.tracks
            .child
            .as_ref()
            .filter(|c| c.parent == self.selected_agent)
    }

    pub(crate) fn close_child(&mut self) {
        self.tracks.child = None;
    }

    pub(crate) fn load_older_child(&mut self) {
        if let Some(child) = self.child_timeline().filter(|c| c.has_older && !c.loading) {
            self.fetch_child(child.first.clone());
        }
    }

    fn fetch_child(&mut self, before: Option<AgentTimelineCursor>) {
        let Some(child) = self.tracks.child.as_mut() else {
            return;
        };
        child.loading = true;
        child.before = before.clone();
        child.error = None;
        let command = TrackCommand::Timeline {
            parent: child.parent.clone(),
            child: child.id.clone(),
            before,
        };
        if !self.send_track(command) {
            self.close_child();
        }
    }

    fn append_child(&mut self, epoch: String, seq: u64, entry: TimelineEntry) {
        let Some(stream) = self.tracks.child.as_mut() else {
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
            self.fetch_child(None);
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
                    .child
                    .as_mut()
                    .filter(|c| c.parent == parent && c.id == child && c.before == before)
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
            } => {
                self.tracks.features = Features {
                    provider,
                    background,
                    detach,
                    stop: background && stop,
                    timeline: provider && projected,
                };
                self.refresh_tracks();
            }
            TrackEvent::Providers { parent, rows } => {
                self.tracks.parents.entry(parent).or_default().providers = rows;
            }
            TrackEvent::Upsert(row) => {
                let rows = &mut self
                    .tracks
                    .parents
                    .entry(row.parent_agent_id.clone())
                    .or_default()
                    .providers;
                if let Some(c) = self
                    .tracks
                    .child
                    .as_mut()
                    .filter(|c| c.parent == row.parent_agent_id && c.id == row.id)
                {
                    let updated = provider_row(self.settings.lang(), &row);
                    c.title = updated.title;
                    c.status = updated.status;
                }
                if let Some(old) = rows.iter_mut().find(|r| r.id == row.id) {
                    *old = row;
                } else {
                    rows.push(row);
                }
            }
            TrackEvent::Remove { parent, child } => {
                if let Some(p) = self.tracks.parents.get_mut(&parent) {
                    p.providers.retain(|r| r.id != child);
                }
                if self
                    .tracks
                    .child
                    .as_ref()
                    .is_some_and(|c| c.parent == parent && c.id == child)
                {
                    self.close_child();
                }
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
            } => {
                if self
                    .tracks
                    .child
                    .as_ref()
                    .is_some_and(|c| c.parent == parent && c.id == child)
                {
                    self.append_child(epoch, seq, *entry);
                }
            }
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
                let Some(c) = self.tracks.child.as_mut().filter(|c| {
                    c.parent == parent && c.id == child && c.before == before && c.loading
                }) else {
                    return;
                };
                if before.is_some() {
                    if reset || c.epoch.as_ref() != Some(&epoch) {
                        self.fetch_child(None);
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
                    self.append_child(epoch, seq, entry);
                }
            }
        }
        self.reconcile_track_menu();
    }
}
