//! Detached history windows are retained alongside the contiguous subscription tail.
//! Only a page reaching the tail's left edge can move its backward paging cursor.

use super::{
    ActiveTab, ConnectionStatus, Page, ProjectInfo, State, TimelineKind, TimelineLoad,
    TimelinePage, Workspace,
};
use crate::bridge::{BridgeCommand, TimelineWindow};
use crate::i18n::tr;
use crate::timeline::Slot;
use crate::timeline_cache::{self, SavedTimeline};
use crate::{composer, timeline};
use paseo_protocol::{
    AgentTimelineCursor as Cursor, AgentTimelineListPromptsResponsePayload, AgentTimelinePrompt,
};
use rune::Tx;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

/// How long after a change a timeline is saved.
const SAVE_IDLE: std::time::Duration = std::time::Duration::from_secs(1);
const SAVE_RUNNING: std::time::Duration = std::time::Duration::from_secs(10);

/// The workspaces of an earlier run of the app are the ones that show.
pub(crate) struct SavedDirectory {
    pub(super) server_id: String,
    timelines: PathBuf,
    pub(super) workspaces: BTreeSet<String>,
    /// The agents whose saved rows were looked for.
    read: HashSet<String>,
}

#[derive(Debug)]
pub(super) struct Window {
    start: u64,
    end: u64,
    has_older: bool,
}

pub(super) struct Jump {
    request: u64,
    target: Cursor,
    find: bool,
}

impl TimelinePage {
    fn record_window(&mut self, window: &TimelineWindow) {
        if self.start_cursor.is_none() {
            self.start_cursor = Some(window.start_cursor.clone());
            self.has_older = window.has_older;
            return;
        }
        self.retained.push(Window {
            start: window.start_cursor.seq,
            end: window.end_cursor.seq,
            has_older: window.has_older,
        });
        self.merge_windows();
    }

    fn merge_windows(&mut self) {
        self.retained.sort_by_key(|range| range.start);
        self.retained.dedup_by(|right, left| {
            if right.start > left.end.saturating_add(1) {
                return false;
            }
            left.end = left.end.max(right.end);
            true
        });
        self.connect_windows();
    }

    fn connect_windows(&mut self) {
        let Some(tail) = &mut self.start_cursor else {
            return;
        };
        while self
            .retained
            .last()
            .is_some_and(|range| range.end.saturating_add(1) >= tail.seq)
        {
            let range = self.retained.pop().unwrap();
            if range.start <= tail.seq {
                tail.seq = range.start;
                self.has_older = range.has_older;
                self.older_failed = false;
            }
        }
    }

    /// Evicting live rows opens a gap after pinned history. Keep the old tail's
    /// original backward boundary on that history, including its has_older flag.
    /// Once a rewind removed the pinned rows, trimming drops from the head again
    /// and the oldest cursor follows the new head (#687).
    pub(super) fn advance_tail(&mut self, cursor: Cursor) {
        if !self.retention.head_dropped
            && let Some(end) = self.retention.protected_through
        {
            if let Some(start) = &self.start_cursor
                && start.seq <= end
            {
                self.retained.push(Window {
                    start: start.seq,
                    end,
                    has_older: self.has_older,
                });
            }
            self.start_cursor = Some(cursor);
        } else {
            self.trim_windows(cursor.seq);
            if self.retained.is_empty() {
                self.start_cursor = Some(cursor);
            }
        }
    }

    fn trim_windows(&mut self, first: u64) {
        self.retained.retain(|range| range.end >= first);
        if let Some(head) = self.retained.first_mut() {
            head.start = first;
            head.has_older = true;
        }
    }

    /// One load button immediately above each window except the oldest.
    pub(crate) fn gaps(&self) -> impl Iterator<Item = u64> + '_ {
        self.retained
            .iter()
            .map(|range| range.start)
            .chain(self.start_cursor.iter().map(|at| at.seq))
            .skip(1)
    }

    pub(super) fn oldest(&self) -> Option<u64> {
        if let Some(range) = self.retained.first() {
            return range.has_older.then_some(range.start);
        }
        self.start_cursor
            .as_ref()
            .filter(|_| self.has_older)
            .map(|at| at.seq)
    }

    pub(super) fn is_boundary(&self, seq: u64) -> bool {
        self.start_cursor
            .as_ref()
            .is_some_and(|at| at.seq == seq && self.has_older)
            || self
                .retained
                .iter()
                .any(|range| range.start == seq && range.has_older)
    }

    /// The fetch is exclusive of the boundary it extends. A concurrent jump or
    /// retention trim may already have changed that boundary.
    pub(super) fn finish_before(&mut self, start: Option<Cursor>, has_older: bool) -> bool {
        let Some(previous) = self.requested_start.as_ref() else {
            return false;
        };
        if !self.is_boundary(previous.seq)
            || self
                .start_cursor
                .as_ref()
                .is_none_or(|at| at.epoch != previous.epoch)
        {
            self.viewport.set(None);
            self.older_failed = false;
            self.requested_start = None;
            return false;
        }
        if start
            .as_ref()
            .is_some_and(|next| next.epoch != previous.epoch || next.seq >= previous.seq)
        {
            self.fail_older();
            return false;
        }
        let older = has_older && start.is_some();
        if let Some(range) = self
            .retained
            .iter_mut()
            .find(|range| range.start == previous.seq)
        {
            range.has_older = older;
            if let Some(next) = start {
                range.start = next.seq;
            }
        } else {
            self.has_older = older;
            if start.is_some() {
                self.start_cursor = start;
            }
        }
        self.merge_windows();
        self.requested_start = None;
        self.older_failed = false;
        true
    }
}

impl State {
    /// Shows the rows an earlier run of the app saved, until the host's are read.
    pub(crate) fn show_saved_timeline(&mut self, saved: SavedTimeline) {
        if self
            .agent_by_id(&saved.agent_id)
            .is_none_or(|agent| !agent.timeline.is_empty())
        {
            return;
        }
        let page = self
            .timeline_pages
            .entry(saved.agent_id.clone())
            .or_default();
        page.start_cursor = Some(saved.start_cursor);
        page.has_older = saved.has_older;
        page.active_segment_start_seq = saved.active_segment_start_seq;
        let mut entries = saved.entries;
        for entry in &mut entries {
            entry.streaming = false;
        }
        self.merge_live_agent_history(&saved.agent_id, entries, false);
        if let Some(page) = self.timeline_pages.get_mut(&saved.agent_id) {
            page.unsaved = false;
        }
    }

    /// Saves the timelines that changed, less often while a turn streams into them.
    pub(crate) fn poll_saved_timelines(&mut self, tx: &mut Tx) {
        if !self.live_mode || !matches!(self.connection, ConnectionStatus::Connected { .. }) {
            return;
        }
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        let mut wake: Option<std::time::Instant> = None;
        for (id, page) in &self.timeline_pages {
            if !page.unsaved || !page.history_ready || page.load != TimelineLoad::Idle {
                continue;
            }
            let running = self
                .agent_by_id(id)
                .is_some_and(|agent| agent.turn_running());
            let at = now + if running { SAVE_RUNNING } else { SAVE_IDLE };
            let at = page.save_at.map_or(at, |set| set.min(at));
            due.push((id.clone(), at));
            if at > now {
                wake = Some(wake.map_or(at, |first| first.min(at)));
            }
        }
        for (id, at) in due {
            let page = self.timeline_pages.get_mut(&id).unwrap();
            if at > now {
                page.save_at = Some(at);
                continue;
            }
            page.unsaved = false;
            page.save_at = None;
            if let Some(commands) = &self.bridge_commands
                && let Some(server_id) = crate::state::displayed_host(self)
                && let Some(timeline) = self.saved_timeline(&id)
            {
                let _ = commands.send(BridgeCommand::SaveTimeline {
                    server_id: server_id.to_owned(),
                    timeline: Box::new(timeline),
                });
            }
        }
        if let Some(at) = wake {
            tx.wake_after(at - now);
        }
    }

    fn saved_timeline(&self, id: &str) -> Option<SavedTimeline> {
        let page = self.timeline_pages.get(id)?;
        let start = page.start_cursor.as_ref()?;
        let agent = self.agent_by_id(id)?;
        let older = page.has_older || !page.retained.is_empty();
        Some(SavedTimeline {
            active_segment_start_seq: page.active_segment_start_seq,
            ..SavedTimeline::new(id, &agent.timeline, start, older)
        })
    }

    /// Saves what [`Self::poll_saved_timelines`] still waits with, before the app quits or the
    /// rows may miss some of the host's.
    pub(crate) fn flush_saved_timelines(&mut self) {
        let home = &self.support.home;
        let live = self.live_mode && !home.as_os_str().is_empty();
        let Some(server_id) = crate::state::displayed_host(self).filter(|_| live) else {
            return;
        };
        let folder = timeline_cache::directory(home, server_id);
        let ready = |page: &TimelinePage| {
            page.unsaved && page.history_ready && page.load == TimelineLoad::Idle
        };
        for (id, page) in &self.timeline_pages {
            if ready(page)
                && let Some(timeline) = self.saved_timeline(id)
            {
                timeline_cache::save(&folder, &timeline);
            }
        }
        for page in self.timeline_pages.values_mut().filter(|page| ready(page)) {
            page.unsaved = false;
            page.save_at = None;
        }
    }

    /// Shows the workspaces an earlier run of the app saved, until the host lists its own.
    pub(crate) fn show_saved_directory(
        &mut self,
        server_id: &str,
        timelines: PathBuf,
        workspaces: Vec<Workspace>,
        projects: Vec<ProjectInfo>,
    ) {
        // The window of a workspace that is not saved waits for the host.
        let missing = self.initial_project.as_ref().is_some_and(|target| {
            !workspaces.iter().any(|own| {
                crate::sidebar_model::project_key(own) == target.project_id
                    && target.workspace_id.as_ref().is_none_or(|id| *id == own.id)
            })
        });
        if self.directory_loaded || self.active_host.is_some() || missing {
            return;
        }
        self.connect_drafts(server_id, "");
        self.connect_layout(server_id, "");
        self.projects = projects;
        self.projects_loaded = true;
        let listed = workspaces.iter().map(|own| own.id.clone()).collect();
        let selected = self.replace_live_workspaces(workspaces);
        self.saved_directory = Some(SavedDirectory {
            server_id: server_id.to_owned(),
            timelines,
            workspaces: listed,
            read: HashSet::new(),
        });
        if selected {
            self.notify_selected_agent();
        }
        crate::sidebar_rows::reconcile(self);
    }

    /// Reads the saved rows of the agents in view while only the saved workspaces show.
    pub(crate) fn poll_saved_directory(&mut self) -> bool {
        if self.saved_directory.is_none() {
            return false;
        }
        let mut ids: Vec<String> = self.visible_agent_ids().map(str::to_owned).collect();
        ids.push(self.selected_agent.clone());
        let mut changed = false;
        for id in ids {
            let Some(shown) = &mut self.saved_directory else {
                break;
            };
            if shown.read.insert(id.clone())
                && let Some(saved) = timeline_cache::load(&shown.timelines, &id)
            {
                self.show_saved_timeline(saved);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn next_navigation_request(&mut self) -> u64 {
        self.next_timeline_request += 1;
        self.next_timeline_request
    }

    pub(crate) fn timeline_scroll_key(&self) -> String {
        self.timeline_key("timeline-scroll")
    }

    /// The timeline above the active composer.
    pub(crate) fn composer_scroll_key(&self) -> String {
        match self.chat_composer_key() {
            Some(key) => crate::view::pane_key(key.chat, "timeline-scroll"),
            None => self.timeline_scroll_key(),
        }
    }

    /// The host's index of an agent's prompts, as far as it was read.
    pub(crate) fn prompt_index(&self, agent_id: &str) -> &[AgentTimelinePrompt] {
        self.timeline_pages
            .get(agent_id)
            .map_or(&[], |page| &page.prompts)
    }

    fn timeline_slots(&self, agent: &super::AgentSession) -> Vec<Slot> {
        timeline::present_slots(
            &agent.timeline,
            &self.timeline_transforms.borrow().shown(&agent.id),
            self.prompt_index(&agent.id),
            agent.turn_running(),
            self.settings.auto_expand_reasoning,
            self.settings.turn_display_mode,
            &self.timeline_expanded,
        )
    }

    /// `key` as the focused pane's timeline prefixes it.
    fn timeline_key(&self, key: &str) -> String {
        let pane_id = self.selected_workspace_layout().and_then(|layout| {
            matches!(layout.root, super::SplitNode::Group { .. }).then_some(layout.focused_pane_id)
        });
        crate::view::pane_key(pane_id, key)
    }

    pub(crate) fn timeline_active(&self) -> bool {
        self.page == Page::Workspace
            && self.active_tab == ActiveTab::Agent
            && self.selected_agent().is_some()
    }

    pub(crate) fn timeline_epoch(&self) -> Option<&str> {
        self.timeline_epoch_of(&self.selected_agent)
    }

    fn timeline_epoch_of(&self, agent_id: &str) -> Option<&str> {
        self.timeline_pages
            .get(agent_id)
            .and_then(|page| page.start_cursor.as_ref())
            .map(|cursor| cursor.epoch.as_str())
            .or_else(|| {
                self.agent_by_id(agent_id)?
                    .timeline
                    .iter()
                    .rev()
                    .find_map(|row| Some(row.position.as_ref()?.epoch.as_str()))
            })
    }

    pub(super) fn cancel_inactive_navigation(&mut self) {
        let active = self.timeline_active();
        for (id, page) in &mut self.timeline_pages {
            if !active || id != &self.selected_agent {
                page.jump = None;
            }
        }
        if !active || !self.find.open_for(&self.selected_agent) {
            self.find = Default::default();
        }
    }

    pub(crate) fn poll_navigation(&mut self, tx: &mut Tx) -> bool {
        self.request_prompts();
        if !self.timeline_active() {
            self.cancel_inactive_navigation();
            return false;
        }
        self.poll_find(tx)
    }

    /// Whether a pane shows the timeline of the agent.
    fn shows_timeline(&self, agent_id: &str) -> bool {
        self.page == Page::Workspace
            && (self.selected_agent == agent_id && self.timeline_active()
                || self.visible_agent_ids().any(|id| id == agent_id))
    }

    /// Asks the host for the prompts of the agents in view that need them.
    fn request_prompts(&mut self) {
        if !matches!(self.connection, ConnectionStatus::Connected { .. }) {
            return;
        }
        let wanted: Vec<String> = self
            .timeline_pages
            .iter()
            .filter(|(id, page)| {
                page.prompt_request.is_none()
                    && page.load == TimelineLoad::Idle
                    && self.shows_timeline(id)
                    && self.timeline_epoch_of(id).is_some()
                    // Also what the turns at the edges of the loaded rows began with.
                    && (self.settings.chat_outline_enabled && self.selected_agent == **id
                        || self
                            .agent_by_id(id)
                            .is_some_and(|agent| timeline::lacks_prompt(&agent.timeline)))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for agent_id in wanted {
            let request_id = self.next_navigation_request();
            if self.bridge_commands.as_ref().is_some_and(|commands| {
                commands
                    .send(BridgeCommand::ListTimelinePrompts {
                        agent_id: agent_id.clone(),
                        request_id,
                    })
                    .is_ok()
            }) {
                self.timeline_pages
                    .get_mut(&agent_id)
                    .unwrap()
                    .prompt_request = Some(request_id);
            }
        }
    }

    pub(crate) fn finish_prompts(
        &mut self,
        agent_id: &str,
        request: u64,
        result: Option<AgentTimelineListPromptsResponsePayload>,
    ) {
        if !self.shows_timeline(agent_id) {
            if let Some(page) = self.timeline_pages.get_mut(agent_id)
                && page.prompt_request == Some(request)
            {
                page.prompt_request = None;
            }
            return;
        }
        let Some(index) = result else { return };
        if self.timeline_epoch_of(agent_id) != Some(index.epoch.as_str()) {
            return;
        }
        let Some(page) = self.timeline_pages.get_mut(agent_id) else {
            return;
        };
        if page.prompt_request != Some(request) {
            return;
        }
        // Keep the completed token, including unsupported hosts. Reset/reconnect clears it.
        if index.agent_id == agent_id && index.error.0.is_none() {
            page.prompts = index.prompts;
        }
    }

    pub(crate) fn cancel_jump(&mut self) {
        if let Some(page) = self.timeline_pages.get_mut(&self.selected_agent) {
            page.jump = None;
        }
    }

    pub(crate) fn reveal_timeline_entry(&mut self, id: &str, tx: &mut Tx) {
        self.close_find_for_jump();
        self.center_entry(id, false, tx);
    }

    pub(crate) fn reveal_timeline_seq(&mut self, seq: u64, tx: &mut Tx) {
        let Some(epoch) = self.timeline_epoch() else {
            return;
        };
        let cursor = Cursor {
            epoch: epoch.to_owned(),
            seq,
        };
        if let Some(entry) = self.selected_agent().and_then(|agent| {
            agent
                .timeline
                .iter()
                .find(|entry| entry.contains_seq(&cursor.epoch, seq))
        }) {
            self.reveal_timeline_entry(&entry.id.clone(), tx);
        } else {
            self.close_find_for_jump();
            if !self.request_window(cursor, false) {
                self.window_failed(false);
            }
        }
    }

    pub(crate) fn request_window(&mut self, target: Cursor, find: bool) -> bool {
        let agent_id = self.selected_agent.clone();
        let request_id = self.next_navigation_request();
        let page = self.timeline_pages.entry(agent_id.clone()).or_default();
        page.jump = None;
        // Upstream planTimelinePromptJump: reserve half the 40-row page for context
        // after the destination. The before cursor itself is exclusive.
        let cursor = Cursor {
            epoch: target.epoch.clone(),
            seq: target.seq.saturating_add(21),
        };
        if self.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::FetchTimelineWindow {
                    agent_id,
                    cursor,
                    request_id,
                })
                .is_ok()
        }) {
            page.jump = Some(Jump {
                request: request_id,
                target,
                find,
            });
            true
        } else {
            false
        }
    }

    fn window_failed(&mut self, find: bool) {
        if find {
            self.find.reveal_failed();
        } else {
            self.visible_error = Some(super::VisibleError {
                title: tr(
                    self.settings.lang(),
                    "エージェントの履歴を更新できませんでした。",
                )
                .into(),
                message: tr(self.settings.lang(), "再試行してください。").into(),
            });
        }
    }

    pub(crate) fn finish_window(
        &mut self,
        agent_id: &str,
        request: u64,
        result: Result<TimelineWindow, String>,
        tx: &mut Tx,
    ) {
        if self.selected_agent != agent_id || !self.timeline_active() {
            return;
        }
        let Some(page) = self.timeline_pages.get_mut(agent_id) else {
            return;
        };
        if page
            .jump
            .as_ref()
            .is_none_or(|jump| jump.request != request)
        {
            return;
        }
        let Jump { target, find, .. } = page.jump.take().unwrap();
        if page
            .start_cursor
            .as_ref()
            .is_some_and(|at| at.epoch != target.epoch)
        {
            return;
        }
        let window = match result {
            Ok(window)
                if window.start_cursor.epoch == target.epoch
                    && window.end_cursor.epoch == target.epoch =>
            {
                window
            }
            Err(error) if find && error.contains("History changed; search again") => {
                self.find.history_reset(agent_id);
                return;
            }
            _ => return self.window_failed(find),
        };
        if !window
            .entries
            .iter()
            .any(|entry| entry.contains_seq(&target.epoch, target.seq))
        {
            return self.window_failed(find);
        }
        page.record_window(&window);
        page.viewport.set(None);
        page.active_segment_start_seq = page
            .active_segment_start_seq
            .max(window.active_segment_start_seq);
        self.apply_timeline_retirements(agent_id, &target.epoch, &window.retirements);
        let server_id = crate::state::displayed_host(self).map(str::to_owned);
        composer::load_message_thumbnails(self, server_id.as_deref(), &window.entries);
        self.merge_live_agent_history(agent_id, window.entries, true);
        composer::forget_recorded_sends(self);
        if find {
            self.navigate_find(tx, false);
        } else if let Some(entry) = self.selected_agent().and_then(|agent| {
            agent
                .timeline
                .iter()
                .find(|entry| entry.contains_seq(&target.epoch, target.seq))
        }) {
            self.center_entry(&entry.id.clone(), false, tx);
        } else {
            self.window_failed(false);
        }
    }

    pub(crate) fn center_entry(&mut self, id: &str, find: bool, tx: &mut Tx) {
        if let Some(agent) = self.selected_agent()
            && let Some(at) = agent.timeline.iter().position(|entry| entry.id == id)
        {
            let target = &agent.timeline[at];
            let group = self
                .timeline_slots(agent)
                .into_iter()
                .find(|slot| slot.holds(at))
                .and_then(|slot| match &slot {
                    Slot::Summary { key, .. } => Some(key.clone()),
                    Slot::Work { run, shown, .. }
                        if shown.as_ref().map_or(run.len(), |shown| shown.len()) > 1 =>
                    {
                        Some(slot.key(&agent.timeline))
                    }
                    _ => None,
                });
            let work = matches!(target.kind, TimelineKind::Tool | TimelineKind::Reasoning);
            if find && target.kind == TimelineKind::User {
                self.timeline_expanded.insert(format!("prompt-{id}"));
            }
            self.timeline_expanded.extend(group);
            if work {
                self.timeline_expanded
                    .remove(&format!("collapsed-thought-{id}"));
                self.timeline_expanded.insert(id.to_owned());
            }
        }
        // Rows out of sight are not built: name the one that will hold the message.
        let row = self.selected_agent().and_then(|agent| {
            let at = agent.timeline.iter().position(|entry| entry.id == id)?;
            let slots = self.timeline_slots(agent);
            // An open turn summary comes before the rows it folds.
            let slot = slots.iter().rfind(|slot| slot.holds(at))?;
            Some(crate::view::session::row_key(slot, &agent.timeline))
        });
        let Some(key) = row.map(|key| self.timeline_key(&key)) else {
            return;
        };
        let scroll = self.timeline_scroll_key();
        tx.release_stick_bottom(&scroll);
        // Upstream jumps too (`scrollToIndex`): rows measured on the way would stop a glide.
        if find {
            tx.scroll_center_highlight_in_instant(scroll, key, "timeline-find-active");
        } else {
            tx.scroll_center_in_instant(scroll, key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_live_tail_leaves_a_refetchable_gap_after_pinned_history() {
        let cursor = |seq| Cursor {
            epoch: "a".into(),
            seq,
        };
        let mut page = TimelinePage::default();
        page.finish(None, Some(cursor(1)), false);
        page.retention.protected_through = Some(40);
        page.trimmed(Some(cursor(42)));
        page.trimmed(Some(cursor(43)));
        assert_eq!(page.gaps().collect::<Vec<_>>(), [43]);
        assert_eq!(page.oldest(), None);
        page.older_request = Some(1);
        page.requested_start = Some(cursor(43));
        assert!(page.finish(Some(1), Some(cursor(41)), true));
        assert_eq!(page.start_cursor, Some(cursor(1)));
        assert!(!page.has_older);
    }

    #[test]
    fn rewind_clearing_pinned_rows_moves_the_oldest_cursor_with_the_new_head() {
        let cursor = |seq| Cursor {
            epoch: "a".into(),
            seq,
        };
        let mut page = TimelinePage::default();
        page.finish(None, Some(cursor(1)), false);
        page.retention.protected_through = Some(40);
        // `Retention::cap` reports that live overflow dropped rows from the head because
        // the rewind retired every pinned row.
        page.retention.head_dropped = true;
        page.trimmed(Some(cursor(43)));
        assert!(page.retained.is_empty());
        assert_eq!(page.start_cursor, Some(cursor(43)));
        assert!(page.has_older);
        assert_eq!(page.oldest(), Some(43));
        page.older_request = Some(1);
        page.requested_start = Some(cursor(43));
        assert!(page.finish(Some(1), Some(cursor(1)), false));
        assert_eq!(page.start_cursor, Some(cursor(1)));
        assert!(!page.has_older);
        assert_eq!(page.oldest(), None);
    }

    #[test]
    fn detached_pages_extend_independently_and_coalesce_in_either_order() {
        let cursor = |seq| Cursor {
            epoch: "a".into(),
            seq,
        };
        let mut page = TimelinePage::default();
        page.finish(None, Some(cursor(201)), true);
        for (first, last) in [(121, 160), (41, 80)] {
            page.record_window(&TimelineWindow {
                retirements: vec![],
                active_segment_start_seq: None,
                entries: Vec::new(),
                start_cursor: cursor(first),
                end_cursor: cursor(last),
                has_older: true,
            });
        }
        assert_eq!(page.gaps().collect::<Vec<_>>(), [121, 201]);
        assert_eq!(page.oldest(), Some(41));
        for (before, first) in [(41, 1), (121, 81), (201, 161)] {
            page.older_request = Some(before);
            page.requested_start = Some(cursor(before));
            assert!(page.finish(Some(before), Some(cursor(first)), first > 1));
            assert_eq!(page.oldest(), None);
            if before < 201 {
                assert_eq!(page.start_cursor, Some(cursor(201)));
            }
        }
        assert_eq!(page.start_cursor, Some(cursor(1)));
        assert_eq!(page.gaps().count(), 0);
        assert!(!page.has_older);
    }
}
