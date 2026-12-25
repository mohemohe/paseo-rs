//! Conversation search. A daemon location identifies a message. The occurrence
//! within it is resolved against the same rendered text used to draw its marks.

use crate::bridge::BridgeCommand;
use crate::i18n::{Lang, tr};
use crate::state::{State, TimelineEntry, TimelineKind};
use crate::view::session::highlights;
use paseo_protocol::{
    AgentTimelineCursor, AgentTimelineSearchResponsePayload, AgentTimelineSearchRole as Role,
};
use rune::{TextEdit, Tx};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(120);
const INPUT: &str = "timeline-find-input";

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Debouncing(Instant),
    Searching(u64),
    Loading,
    Ready,
    Failed(Failure),
}

#[derive(PartialEq)]
enum Failure {
    Connection,
    History,
    Reveal,
}

enum Target {
    Remote(u64),
    Local(String),
}

struct Hit {
    target: Target,
    role: Role,
    count: usize,
}

fn role(row: &TimelineEntry) -> Option<Role> {
    match row.kind {
        TimelineKind::User => Some(Role::User),
        TimelineKind::Assistant if row.tool.is_none() => Some(Role::Assistant),
        _ => None,
    }
}

impl Hit {
    fn matches(&self, row: &TimelineEntry, epoch: &str) -> bool {
        role(row) == Some(self.role)
            && match &self.target {
                Target::Remote(seq) => row.contains_seq(epoch, *seq),
                Target::Local(id) => row.id == *id,
            }
    }
}

#[derive(Default)]
pub(crate) struct Find {
    pub input: TextEdit,
    agent: Option<String>,
    phase: Phase,
    epoch: Option<String>,
    hits: Vec<Hit>,
    index: usize,
    occurrence: usize,
    next_cursor: Option<u64>,
    backwards: bool,
    restarted: bool,
    selected: Option<String>,
}

impl Find {
    pub fn open_for(&self, id: &str) -> bool {
        self.agent.as_deref() == Some(id)
    }

    pub fn can_navigate(&self) -> bool {
        self.phase == Phase::Ready && !self.hits.is_empty()
    }

    pub fn status(&self, lang: Lang) -> String {
        match self.phase {
            Phase::Idle => String::new(),
            Phase::Debouncing(_) | Phase::Searching(_) => tr(lang, "検索中…").into(),
            Phase::Loading => tr(lang, "読み込み中…").into(),
            Phase::Failed(_) => tr(lang, "失敗").into(),
            Phase::Ready if self.hits.is_empty() => tr(lang, "一致なし").into(),
            Phase::Ready => {
                let before: usize = self.hits[..self.index].iter().map(|h| h.count).sum();
                let total: usize = self.hits.iter().map(|h| h.count).sum();
                format!("{} / {total}", before + self.occurrence + 1)
            }
        }
    }

    pub fn failure(&self, lang: Lang) -> Option<&'static str> {
        match self.phase {
            Phase::Failed(Failure::Connection) => Some(tr(
                lang,
                "このチャットを検索できませんでした。ホストへの接続を確認して再試行してください。",
            )),
            Phase::Failed(Failure::History) => Some(tr(
                lang,
                "検索中にチャットが変更されました。もう一度検索してください。",
            )),
            Phase::Failed(Failure::Reveal) => Some(tr(
                lang,
                "この一致を表示できませんでした。再試行してください。",
            )),
            _ => None,
        }
    }

    fn reset(&mut self) {
        *self = Self {
            input: std::mem::take(&mut self.input),
            agent: self.agent.take(),
            ..Default::default()
        };
    }

    pub fn history_reset(&mut self, agent_id: &str) {
        if self.open_for(agent_id) && !self.input.text.trim().is_empty() {
            let repeated = self.restarted && !matches!(self.phase, Phase::Ready);
            self.reset();
            self.restarted = true;
            self.phase = if repeated {
                Phase::Failed(Failure::History)
            } else {
                Phase::Debouncing(Instant::now() + DEBOUNCE)
            };
        }
    }

    pub fn disconnected(&mut self) {
        if matches!(
            self.phase,
            Phase::Searching(_) | Phase::Loading | Phase::Debouncing(_)
        ) {
            self.phase = Phase::Failed(Failure::Connection);
        }
    }

    pub fn reveal_failed(&mut self) {
        self.phase = Phase::Failed(Failure::Reveal);
    }

    fn local(&mut self, rows: &[TimelineEntry]) {
        self.hits = rows
            .iter()
            .filter_map(|row| {
                let role = role(row)?;
                let count = highlights::count(&row.body, role, &self.input.text);
                (count > 0).then(|| Hit {
                    target: Target::Local(row.id.clone()),
                    role,
                    count,
                })
            })
            .collect();
        self.phase = Phase::Ready;
    }

    fn step(&mut self, previous: bool) {
        self.backwards = previous;
        if previous && self.occurrence > 0 {
            self.occurrence -= 1;
        } else if !previous && self.occurrence + 1 < self.hits[self.index].count {
            self.occurrence += 1;
        } else {
            let len = self.hits.len();
            self.index = if previous {
                (self.index + len - 1) % len
            } else {
                (self.index + 1) % len
            };
            // The actual count may differ from the wire estimate.
            self.occurrence = if previous { usize::MAX } else { 0 };
        }
    }
}

impl State {
    pub(crate) fn open_find(&mut self, tx: &mut Tx) -> bool {
        if self.open_menu.is_some() {
            return false;
        }
        if matches!(
            &self.active_tab,
            crate::state::ActiveTab::Other(crate::state::WorkspaceTab::Terminal { .. })
        ) {
            return crate::terminal::open_find(self, tx);
        }
        if self.can_find_in_file() {
            return self.open_file_find(tx);
        }
        if !self.timeline_active() {
            return false;
        }
        // The panel is drawn on the tab that has the keys.
        self.release_chat();
        if !self.find.open_for(&self.selected_agent) {
            self.find.agent = Some(self.selected_agent.clone());
            self.find_query_changed(tx);
        }
        self.find.input.set_selection(0, self.find.input.text.len());
        tx.focus(INPUT, false);
        true
    }

    pub(crate) fn close_find_for_jump(&mut self) {
        self.cancel_jump();
        self.find.reset();
        self.find.agent = None;
    }

    pub(crate) fn close_find(&mut self, tx: &mut Tx) {
        self.close_find_for_jump();
        tx.blur();
    }

    pub(crate) fn find_marks(&self, entry: &TimelineEntry) -> (&str, Option<usize>) {
        let find = &self.find;
        if find.open_for(&self.selected_agent)
            && find.can_navigate()
            && find.selected.as_deref() == Some(&entry.id)
        {
            (&find.input.text, Some(find.occurrence))
        } else {
            ("", None)
        }
    }

    pub(crate) fn find_query_changed(&mut self, tx: &mut Tx) {
        self.cancel_jump();
        self.find.reset();
        if self.find.input.text.trim().is_empty() {
            return;
        }
        if self.live_mode {
            self.find.phase = Phase::Debouncing(Instant::now() + DEBOUNCE);
            tx.wake_after(DEBOUNCE);
        } else {
            self.local_find();
            self.navigate_find(tx, false);
        }
    }

    pub(crate) fn retry_find(&mut self, tx: &mut Tx) {
        self.find_query_changed(tx);
        tx.focus(INPUT, false);
    }

    pub(crate) fn poll_find(&mut self, tx: &mut Tx) -> bool {
        if self.find.agent.is_some() && !self.find.open_for(&self.selected_agent) {
            self.find = Default::default();
            return true;
        }
        let Phase::Debouncing(due) = self.find.phase else {
            return false;
        };
        if let Some(remaining) = due.checked_duration_since(Instant::now()) {
            tx.wake_after(remaining);
            return false;
        }
        self.search_page();
        true
    }

    fn search_page(&mut self) {
        let request_id = self.next_navigation_request();
        let command = BridgeCommand::SearchTimeline {
            agent_id: self.selected_agent.clone(),
            query: self.find.input.text.trim().to_owned(),
            cursor: self.find.next_cursor,
            request_id,
        };
        self.find.phase = if self
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok())
        {
            Phase::Searching(request_id)
        } else {
            Phase::Failed(Failure::Connection)
        };
    }

    fn local_find(&mut self) {
        let mut find = std::mem::take(&mut self.find);
        if let Some(agent) = self.selected_agent() {
            find.local(&agent.timeline);
        }
        self.find = find;
    }

    pub(crate) fn finish_search(
        &mut self,
        agent_id: &str,
        request: u64,
        result: Result<Option<AgentTimelineSearchResponsePayload>, String>,
        tx: &mut Tx,
    ) {
        if agent_id != self.selected_agent
            || !self.timeline_active()
            || !self.find.open_for(agent_id)
            || self.find.phase != Phase::Searching(request)
        {
            return;
        }
        let page = match result {
            Ok(Some(page)) => page,
            Ok(None) => {
                self.find.reset();
                self.local_find();
                return self.navigate_find(tx, false);
            }
            Err(error) if error.contains("History changed; search again") => {
                return self.find.history_reset(agent_id);
            }
            Err(_) => {
                self.find.phase = Phase::Failed(Failure::Connection);
                return;
            }
        };
        if self
            .timeline_epoch()
            .is_some_and(|epoch| epoch != page.epoch)
            || self
                .find
                .epoch
                .as_ref()
                .is_some_and(|epoch| *epoch != page.epoch)
        {
            return self.find.history_reset(agent_id);
        }
        let find = &mut self.find;
        if page
            .next_cursor
            .0
            .is_some_and(|cursor| cursor <= find.next_cursor.unwrap_or_default())
        {
            find.phase = Phase::Failed(Failure::Connection);
            return;
        }
        find.epoch = Some(page.epoch);
        find.hits.extend(page.locations.into_iter().map(|loc| Hit {
            target: Target::Remote(loc.seq),
            role: loc.role,
            count: usize::try_from(loc.count.unwrap_or(1)).unwrap_or(1),
        }));
        find.next_cursor = page.next_cursor.0;
        if find.next_cursor.is_some() {
            return self.search_page();
        }
        if !find.hits.is_empty() {
            find.index = if find.backwards {
                find.hits.len() - 1
            } else {
                0
            };
            find.occurrence = if find.backwards { usize::MAX } else { 0 };
        }
        self.navigate_find(tx, true);
    }

    pub(crate) fn step_find(&mut self, previous: bool, tx: &mut Tx) {
        if matches!(self.find.phase, Phase::Debouncing(_) | Phase::Searching(_)) {
            self.find.backwards = previous;
        } else if self.find.can_navigate() {
            self.find.step(previous);
            self.navigate_find(tx, true);
        }
    }

    /// Reconcile daemon estimates with rendered occurrences. A projected reply can
    /// own multiple source locations, and a source-only match may no longer draw.
    pub(crate) fn navigate_find(&mut self, tx: &mut Tx, mut allow_fetch: bool) {
        self.find.selected = None;
        while !self.find.hits.is_empty() {
            let find = &self.find;
            let epoch = find.epoch.as_deref().unwrap_or_default();
            let hit = &find.hits[find.index];
            let row = self
                .selected_agent()
                .and_then(|agent| agent.timeline.iter().find(|row| hit.matches(row, epoch)));
            let Some(row) = row else {
                if let Target::Remote(seq) = hit.target
                    && allow_fetch
                {
                    let cursor = AgentTimelineCursor {
                        epoch: epoch.to_owned(),
                        seq,
                    };
                    if self.request_window(cursor, true) {
                        self.find.phase = Phase::Loading;
                        return;
                    }
                }
                return self.find.reveal_failed();
            };
            let id = row.id.clone();
            let count = highlights::count(&row.body, hit.role, &find.input.text);
            let mut start = find.index;
            let mut end = start + 1;
            while start > 0 && find.hits[start - 1].matches(row, epoch) {
                start -= 1;
            }
            while end < find.hits.len() && find.hits[end].matches(row, epoch) {
                end += 1;
            }
            let find = &mut self.find;
            find.index = start;
            find.hits.drain(start + 1..end);
            if count != 0 {
                find.selected = Some(id.clone());
                find.hits[start].count = count;
                find.occurrence = find.occurrence.min(count - 1);
                find.phase = Phase::Ready;
                return self.center_entry(&id, true, tx);
            }
            find.hits.remove(start);
            if !find.hits.is_empty() {
                find.index =
                    (start + find.hits.len() - usize::from(find.backwards)) % find.hits.len();
                find.occurrence = if find.backwards { usize::MAX } else { 0 };
            }
            allow_fetch = true;
        }
        self.find.phase = Phase::Ready;
    }

    pub(crate) fn find_scene(&mut self, query: &str) {
        self.find.agent = Some(self.selected_agent.clone());
        self.find.input = TextEdit::new(query);
        self.local_find();
        if let Some(hit) = self.find.hits.first()
            && let Target::Local(id) = &hit.target
        {
            self.find.selected = Some(id.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::TimelinePosition;
    use paseo_protocol::AgentTimelineSearchLocation;
    use rune::{Env, Runtime};
    use std::sync::mpsc::{self, Receiver};

    const ID: &str = "agent-claude";

    fn setup() -> (Runtime<State>, Receiver<BridgeCommand>) {
        let mut state = State::default();
        let agent = state
            .agent_mut(&state.selected_workspace.clone(), ID)
            .unwrap();
        agent.timeline = [
            (TimelineKind::User, "Foo   Bar and FOO\nbar"),
            (TimelineKind::Assistant, "**foo** bar"),
            (TimelineKind::Reasoning, "foo bar"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (kind, text))| {
            let seq = i as u64 + 1;
            TimelineEntry {
                kind,
                body: text.to_owned(),
                id: seq.to_string(),
                position: Some(Box::new(TimelinePosition {
                    seq,
                    seq_end: seq,
                    epoch: "a".into(),
                    covers: Vec::new(),
                })),
                ..Default::default()
            }
        })
        .collect();
        let (commands, sent) = mpsc::channel();
        state.bridge_commands = Some(commands);
        state.live_mode = true;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.update(|s, tx| {
            assert!(s.open_find(tx));
            s.find.input = TextEdit::new(" foo  BAR ");
            s.find_query_changed(tx);
            assert!(!s.poll_find(tx));
            assert!(sent.try_recv().is_err());
            s.find.phase = Phase::Debouncing(Instant::now() - DEBOUNCE);
            assert!(s.poll_find(tx));
        });
        (rt, sent)
    }

    fn request(sent: &Receiver<BridgeCommand>, expected: Option<u64>) -> u64 {
        let BridgeCommand::SearchTimeline {
            request_id,
            query,
            cursor,
            ..
        } = sent.try_recv().unwrap()
        else {
            panic!("search request")
        };
        assert_eq!(query, "foo  BAR");
        assert_eq!(cursor, expected);
        request_id
    }

    fn result(seq: u64, next: Option<u64>) -> AgentTimelineSearchResponsePayload {
        AgentTimelineSearchResponsePayload {
            request_id: "wire".into(),
            agent_id: ID.into(),
            epoch: "a".into(),
            locations: vec![AgentTimelineSearchLocation {
                role: if seq == 1 {
                    Role::User
                } else {
                    Role::Assistant
                },
                seq,
                count: None,
            }],
            next_cursor: next.into(),
            error: None.into(),
        }
    }

    #[test]
    fn unsupported_host_searches_only_loaded_messages_and_wraps_occurrences() {
        let (mut rt, sent) = setup();
        let id = request(&sent, None);
        rt.update(|s, tx| s.finish_search(ID, id, Ok(None), tx));
        assert_eq!(rt.state.find.status(Lang::Ja), "1 / 3");
        for (previous, expected) in [
            (true, 3),
            (false, 1),
            (false, 2),
            (false, 3),
            (true, 2),
            (true, 1),
        ] {
            rt.update(|s, tx| s.step_find(previous, tx));
            assert_eq!(rt.state.find.status(Lang::Ja), format!("{expected} / 3"));
        }
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn daemon_search_drains_before_selection_and_recounts_rendered_hits() {
        let (mut rt, sent) = setup();
        let id = request(&sent, None);
        rt.update(|s, tx| {
            s.finish_search(ID, id, Ok(Some(result(1, Some(1)))), tx);
            assert_eq!(s.find.status(Lang::Ja), "検索中…");
            assert!(s.find.selected.is_none());
            let next = request(&sent, Some(1));
            s.finish_search(ID, next, Ok(Some(result(2, None))), tx);
            assert_eq!(s.find.selected.as_deref(), Some("1"));
            assert_eq!(s.find.status(Lang::Ja), "1 / 3");
            for (previous, expected) in [(true, 3), (false, 1), (false, 2), (false, 3)] {
                s.step_find(previous, tx);
                assert_eq!(s.find.status(Lang::Ja), format!("{expected} / 3"));
            }
            assert!(sent.try_recv().is_err());
        });
    }

    #[test]
    fn backward_search_selects_last_occurrence_after_draining() {
        let (mut rt, sent) = setup();
        let id = request(&sent, None);
        rt.update(|s, tx| {
            let mut first = result(1, Some(1));
            first.locations[0].count = Some(2);
            s.finish_search(ID, id, Ok(Some(first)), tx);
            s.step_find(true, tx);
            assert!(s.find.selected.is_none());
            let next = request(&sent, Some(1));
            s.finish_search(ID, next, Ok(Some(result(2, None))), tx);
            assert_eq!(s.find.selected.as_deref(), Some("2"));
            assert_eq!(s.find.status(Lang::Ja), "3 / 3");
        });
    }

    #[test]
    fn changing_query_discards_accumulated_and_in_flight_pages() {
        let (mut rt, sent) = setup();
        let id = request(&sent, None);
        rt.update(|s, tx| {
            s.finish_search(ID, id, Ok(Some(result(1, Some(1)))), tx);
            let old = request(&sent, Some(1));
            s.find.input = TextEdit::new("and");
            s.find_query_changed(tx);
            s.search_page();
            let BridgeCommand::SearchTimeline {
                request_id,
                cursor: None,
                query,
                ..
            } = sent.try_recv().unwrap()
            else {
                panic!("fresh search")
            };
            assert_eq!(query, "and");
            s.finish_search(ID, old, Ok(Some(result(2, Some(2)))), tx);
            assert!(s.find.hits.is_empty());
            assert!(sent.try_recv().is_err());
            s.finish_search(ID, request_id, Ok(Some(result(1, None))), tx);
            assert_eq!(s.find.status(Lang::Ja), "1 / 1");
        });
    }

    #[test]
    fn changed_query_and_epoch_drop_stale_results_and_retry_recovers() {
        let (mut rt, sent) = setup();
        let old = request(&sent, None);
        rt.update(|s, tx| {
            s.find_query_changed(tx);
            s.search_page();
            s.finish_search(ID, old, Ok(Some(result(1, None))), tx);
            assert_eq!(s.find.status(Lang::Ja), "検索中…");
            let id = request(&sent, None);
            s.finish_search(ID, id, Err("History changed; search again".into()), tx);
            assert!(matches!(s.find.phase, Phase::Debouncing(_)));
            s.search_page();
            let id = request(&sent, None);
            let mut stale = result(1, None);
            stale.epoch = "obsolete".into();
            s.finish_search(ID, id, Ok(Some(stale)), tx);
            assert!(s.find.failure(Lang::Ja).unwrap().contains("変更"));
            s.retry_find(tx);
            s.search_page();
            let id = request(&sent, None);
            s.finish_search(ID, id, Err("offline".into()), tx);
            assert!(s.find.failure(Lang::Ja).unwrap().contains("接続"));
            s.retry_find(tx);
            s.search_page();
            let id = request(&sent, None);
            let mut empty = result(1, None);
            empty.locations.clear();
            s.finish_search(ID, id, Ok(Some(empty)), tx);
            assert_eq!(s.find.status(Lang::Ja), "一致なし");
            assert!(!s.find.can_navigate());
        });
    }
}
