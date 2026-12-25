//! The timeline's rows, built only while they are near the viewport: a task that ran for hours
//! holds thousands, and a frame must not cost more for the ones out of sight.
//!
//! The view lays out what each row is ([`StreamRow`]); Rune then builds the rows it mounts from
//! the state alone, so [`Source`] finds the pane's timeline there again.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use rune::{El, GrowthSpec, col, el, row};

use super::{
    AgentSession, SessionPane, State, Theme, TimelineEntry, TimelineKind, plugin_row_input,
    stream_item,
};
use crate::i18n::tr;
use crate::state::turn_overlay::TurnOverlay;
use crate::timeline::{self, Shape, Slot};

/// A row's height before it was first built: between a tool row's and a short reply's.
const ESTIMATED_ROW: f32 = 80.0;
/// A collapsed tool row's height.
const ESTIMATED_CALL: f32 = 34.0;
/// How far past the viewport rows stay built, in viewports each side, and how close the edge of
/// the built rows may come before more are built.
const OVERSCAN: (f32, f32) = (1.0, 0.75);

/// Whose timeline a pane shows.
enum Owner {
    Agent { focused: bool },
    Archived,
    Child(String),
    Remote { prefix: String, server_id: String },
}

/// Finds a pane's timeline in the state, for the rows built after the view returned.
pub(super) struct Source {
    pub compact: bool,
    pub theme: Theme,
    pub viewport: rune::Live<[f32; 4]>,
    pane: Option<u64>,
    agent: String,
    owner: Owner,
    /// Where each plugin row is drawn, by the id of its timeline row.
    plugins: RefCell<HashMap<String, rune::Live<[f32; 4]>>>,
    /// The body key of each prompt built so far, by its row's id.
    prompts: RefCell<BTreeMap<String, String>>,
    /// Who to name above a prompt, by its row's id.
    pub authors: RefCell<HashMap<String, paseo_protocol::UserMessageAuthor>>,
}

impl Source {
    pub fn new(
        access: &super::SessionAccess<'_>,
        agent: &AgentSession,
        pane: Option<u64>,
        compact: bool,
        theme: &Theme,
    ) -> Rc<Self> {
        use super::SessionAccess::*;
        Rc::new(Self {
            compact,
            theme: *theme,
            viewport: rune::Live::new([0.0; 4]),
            pane,
            agent: agent.id.clone(),
            owner: match access {
                Focused => Owner::Agent { focused: true },
                Unfocused { .. } | Chat { .. } => Owner::Agent { focused: false },
                ReadOnly => Owner::Archived,
                Child { timeline } => Owner::Child(timeline.id.clone()),
                Remote {
                    key_prefix,
                    server_id,
                } => Owner::Remote {
                    prefix: (*key_prefix).to_owned(),
                    server_id: (*server_id).to_owned(),
                },
            },
            plugins: RefCell::default(),
            prompts: RefCell::default(),
            authors: RefCell::default(),
        })
    }

    pub fn session<'a>(
        self: &'a Rc<Self>,
        agent: &'a AgentSession,
        child: Option<&'a super::ChildTimeline>,
    ) -> SessionPane<'a> {
        let (server_id, prefix) = match &self.owner {
            Owner::Remote { prefix, server_id } => {
                (Some(server_id.as_str()), Some(prefix.as_str()))
            }
            _ => (None, None),
        };
        SessionPane {
            compact: self.compact,
            id: self.pane,
            focused: matches!(self.owner, Owner::Agent { focused: true }),
            interactive: matches!(self.owner, Owner::Agent { .. } | Owner::Child(_)),
            remote: server_id.is_some(),
            server_id,
            prefix,
            agent,
            agent_id: child.map_or(&agent.id, |child| &child.id),
            cwd: &agent.config.cwd,
            source: self,
            child,
        }
    }

    /// `build` with the pane's timeline as the state has it now, or nothing once it is gone.
    pub fn with(
        self: &Rc<Self>,
        state: &State,
        build: impl FnOnce(SessionPane<'_>, &[TimelineEntry]) -> Option<El>,
    ) -> El {
        let listed = || {
            state
                .workspaces
                .iter()
                .flat_map(|workspace| &workspace.agents)
                .find(|agent| agent.id == self.agent)
        };
        let agent = match &self.owner {
            Owner::Agent { .. } => listed(),
            Owner::Archived => state
                .history_controls
                .archived_tabs
                .get(&self.agent)
                .map(|tab| &tab.session),
            Owner::Remote { server_id, .. } => state
                .remote_view(server_id, &self.agent)
                .map(|view| &view.session),
            Owner::Child(id) => {
                // Its history stays readable once the parent is archived.
                let archived;
                let agent = match listed() {
                    Some(agent) => agent,
                    None => {
                        archived = AgentSession {
                            id: self.agent.clone(),
                            ..Default::default()
                        };
                        &archived
                    }
                };
                return state
                    .child_timeline(&self.agent, id)
                    .and_then(|child| build(self.session(agent, Some(child)), &child.entries))
                    .unwrap_or_else(el);
            }
        };
        agent
            .and_then(|agent| build(self.session(agent, None), &agent.timeline))
            .unwrap_or_else(el)
    }

    /// Notes the prompt body `key` measures, so a resize measures it again.
    pub fn measure_prompt(&self, id: &str, key: &str) {
        self.prompts
            .borrow_mut()
            .insert(id.to_owned(), key.to_owned());
    }

    pub fn prompts(&self) -> Vec<(String, String)> {
        let prompts = self.prompts.borrow();
        prompts
            .iter()
            .map(|(id, key)| (id.clone(), key.clone()))
            .collect()
    }

    pub fn has_plugins(&self) -> bool {
        !self.plugins.borrow().is_empty()
    }

    pub fn plugin_rect(&self, id: &str) -> Option<rune::Live<[f32; 4]>> {
        self.plugins.borrow().get(id).cloned()
    }

    /// Every plugin row of the stream is known here, built or not: one that scrolls away keeps
    /// its tree while it stays in the stream.
    pub fn register_plugins(
        &self,
        state: &State,
        session: SessionPane<'_>,
        slots: &[Slot],
        rows: &[TimelineEntry],
    ) {
        for entry in slots.iter().filter_map(|slot| slot.plugin_row(rows)) {
            let Some((_, key, input)) = plugin_row_input(state, session, entry) else {
                continue;
            };
            let rect = rune::Live::new([0.0; 4]);
            state.plugin_rows.borrow_mut().push(super::PluginRow {
                key,
                input,
                viewport: self.viewport.clone(),
                rect: rect.clone(),
            });
            self.plugins.borrow_mut().insert(entry.id.clone(), rect);
        }
    }
}

enum Content {
    Item(Slot),
    /// Loads the history missing above the row at this seq.
    LoadGap(u64),
}

pub(super) struct StreamRow {
    key: String,
    /// The space under the row. A row owns the gap below it, so prepending history never moves
    /// the first row under the reader.
    below: f32,
    content: Content,
    /// The timeline row's id when this is a prompt.
    prompt: Option<String>,
}

/// The rows for `slots`, with a load button above each of `gaps` (the first seq after it).
pub(super) fn rows(
    session: SessionPane<'_>,
    slots: &[Slot],
    entries: &[TimelineEntry],
    gaps: impl Iterator<Item = u64>,
) -> Vec<StreamRow> {
    let mut gaps = gaps.peekable();
    let mut rows: Vec<StreamRow> = Vec::with_capacity(slots.len());
    let mut above: Option<Shape> = None;
    for slot in slots {
        let shape = slot.shape(entries);
        let first = slot.first_row().and_then(|index| entries.get(index));
        let mut below_above = above.map_or(0.0, |above| timeline::gap_between(above, shape));
        if let Some(&cursor) = gaps.peek()
            && first
                .and_then(|row| row.position.as_ref())
                .is_some_and(|at| at.seq >= cursor)
        {
            gaps.next();
            rows.push(StreamRow {
                key: session.key(&format!("stream-gap-{cursor}")),
                below: std::mem::take(&mut below_above),
                content: Content::LoadGap(cursor),
                prompt: None,
            });
        } else if let Some(row) = rows.last_mut() {
            row.below = below_above;
        }
        rows.push(StreamRow {
            key: session.key(&row_key(slot, entries)),
            below: 0.0,
            content: Content::Item(slot.clone()),
            prompt: first
                .filter(|row| row.kind == TimelineKind::User)
                .map(|row| row.id.clone()),
        });
        above = Some(shape);
    }
    rows
}

/// The key of the row that draws `slot`, before its pane's prefix.
pub(crate) fn row_key(slot: &Slot, entries: &[TimelineEntry]) -> String {
    format!("stream-{}", slot.key(entries))
}

/// The slot whose menu or statistics card is open, if it is one of `rows`.
fn overlay_owner<'a>(
    state: &State,
    session: SessionPane<'_>,
    rows: &'a [StreamRow],
    entries: &[TimelineEntry],
) -> Option<&'a Slot> {
    let owns = |row: &StreamRow, slot: &Slot| match &state.turn_overlay {
        TurnOverlay::Closed => false,
        TurnOverlay::Rewind(open) => row.prompt.as_ref().is_some_and(|id| {
            open == id || *open == session.key(&format!("timeline-entry-{id}-rewind"))
        }),
        TurnOverlay::Fork(open) => *open == session.key(&slot.key(entries)),
        TurnOverlay::Stats { key, .. } => *key == slot.key(entries),
    };
    if matches!(state.turn_overlay, TurnOverlay::Closed) {
        return None;
    }
    rows.iter().find_map(|row| match &row.content {
        Content::Item(slot) if owns(row, slot) => Some(slot),
        _ => None,
    })
}

/// The list of `rows`. The menu or card open over one of them goes to `layer` now: the row
/// itself is built after the layer is drawn up.
pub(super) fn list(
    state: &State,
    session: SessionPane<'_>,
    rows: Vec<StreamRow>,
    entries: &[TimelineEntry],
    track: Option<&AgentSession>,
    layer: &mut Vec<El>,
) -> El {
    let source = session.source;
    if let Some(item) =
        overlay_owner(state, session, &rows, entries).and_then(|slot| slot.item(entries))
    {
        drop(stream_item(
            state,
            &item,
            None,
            &source.theme,
            layer,
            session,
        ));
    }
    let version = keys_version(&rows);
    let rows: Rc<[StreamRow]> = rows.into();
    let (keys, built, source) = (rows.clone(), rows.clone(), source.clone());
    let mut list = col()
        .key(session.key("timeline-rows"))
        .w_full()
        .growth(GrowthSpec::default())
        // Rows appear and resize at once, as upstream's do.
        .instant_changes()
        .virtual_rows(
            rows.len(),
            ESTIMATED_ROW,
            move |_: &State, index| keys[index].key.clone().into(),
            move |state: &State, index| build(state, &source, &built[index]),
        )
        .virtual_rows_version(version)
        .virtual_overscan(OVERSCAN.0, OVERSCAN.1);
    if let Some(agent) = track {
        let agent = agent.id.clone();
        list = list.on_visible_rows(move |state: &mut State, visible| {
            let outline = state.settings.chat_outline_enabled;
            let Some(page) = state.timeline_pages.get_mut(&agent) else {
                return false;
            };
            page.first_row = rows
                .get(visible.clone())
                .unwrap_or_default()
                .iter()
                .find(|row| match &row.content {
                    // An older page can put calls before this group, which renames it.
                    Content::Item(Slot::Work { run, .. }) => run.start > 0,
                    Content::Item(slot) => !matches!(slot, Slot::Footer { .. }),
                    Content::LoadGap(_) => false,
                })
                .map(|row| row.key.clone());
            // The prompt being read is the last one that starts at or above the viewport's top.
            let above = rows.get(..=visible.start).unwrap_or_default();
            let reading = above.iter().rev().find_map(|row| row.prompt.as_ref());
            page.outline.read(reading) && outline
        });
    }
    list
}

fn keys_version(rows: &[StreamRow]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for row in rows {
        row.key.hash(&mut hasher);
    }
    hasher.finish()
}

fn build(state: &State, source: &Rc<Source>, stream_row: &StreamRow) -> El {
    let content = source.with(state, |session, entries| match &stream_row.content {
        Content::Item(slot) => {
            let item = slot.item(entries)?;
            let run = match slot {
                Slot::Work { run, .. } => Some(run.clone()),
                _ => None,
            };
            // `list` already placed the overlay open over this row.
            let layer = &mut Vec::new();
            Some(stream_item(
                state,
                &item,
                run,
                &source.theme,
                layer,
                session,
            ))
        }
        Content::LoadGap(cursor) => Some(load_gap(state, session, *cursor, &source.theme)),
    });
    col().w_full().pb(stream_row.below).child(content)
}

fn load_gap(state: &State, session: SessionPane<'_>, cursor: u64, t: &Theme) -> El {
    let lang = state.settings.lang();
    let loading = state
        .timeline_pages
        .get(&session.agent.id)
        .is_some_and(|page| page.older_request.is_some());
    let label = if loading {
        tr(lang, "読み込み中…")
    } else {
        tr(lang, "履歴をさらに読み込む")
    };
    let agent = session.agent.id.clone();
    row()
        .w_full()
        .center()
        .pt(12.0)
        .child(super::super::action_button(
            session.key(&format!("timeline-load-gap-{cursor}")),
            label,
            label,
            !loading,
            t.surface2,
            t.foreground,
            move |state, _| {
                state.load_timeline_before_for(&agent, cursor);
            },
        ))
}

/// The calls of an opened summary over a long run, built near its own viewport only. `start` is
/// where `run` begins in the timeline's rows.
pub(super) fn calls(
    key: String,
    source: &Rc<Source>,
    run: &[TimelineEntry],
    start: usize,
    place: impl Fn(usize) -> super::WorkRow + 'static,
) -> El {
    let ids: Vec<String> = run.iter().map(|row| row.id.clone()).collect();
    let keys: Vec<String> = ids.iter().map(|id| format!("call-{id}")).collect();
    let source = source.clone();
    col()
        .key(key)
        .w_full()
        .growth(GrowthSpec::default())
        .instant_changes()
        .virtual_rows(
            run.len(),
            ESTIMATED_CALL,
            move |_: &State, index| keys[index].clone().into(),
            move |state: &State, index| {
                let call = source.with(state, |session, entries| {
                    // Past a row that a plugin hides, the calls sit further on.
                    let mut rest = entries.get(start + index..)?.iter();
                    let entry = rest.find(|entry| entry.id == ids[index])?;
                    let theme = &source.theme;
                    Some(super::tool_row(state, entry, place(index), theme, session))
                });
                col().w_full().child(call)
            },
        )
}
