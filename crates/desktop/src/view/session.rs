//! An agent tab's content: the timeline, a pending permission card and the composer.
//!
//! The timeline follows upstream's agent stream (`components/agent-stream/**`,
//! `components/message.tsx`): prompts in right-aligned bubbles, replies as unboxed Markdown in
//! the centred 820 pt column, tool calls and thoughts as collapsed rows that fold into a
//! summary row when several follow each other, notices as tinted rows, and a footer under each
//! finished turn with copy, fork, statistics and working time.

mod find_panel;
pub(crate) mod highlights;
pub(crate) mod outline;
mod stream;
mod turn_actions;
pub(crate) use stream::row_key;
pub(super) use turn_actions::metric_rows;

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::LazyLock;

use rune::{Color, Cycle, El, Icon, ScrollSpec, Tx, col, el, icon, memo, row, text};
use rune_kit::{CodeFrame, Highlight, Markdown, Menu, MenuItem, Placement};

#[path = "permission.rs"]
mod permission;
use super::ScrollBarExt;
use crate::composer::{self, Creation, PendingRow};
use crate::file_links;
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::sidebar_model::iso_millis;
use crate::state::{
    AgentSession, ComposerDraftKey, ConnectionStatus, State, TimelineEntry, TimelineKind,
    TimelineLoad, TimelineViewport, toggle_standalone_tool_row, toggle_timeline_row,
};
use crate::theme::{self, Theme, metrics, type_scale};
use crate::timeline::{
    self, Shape, Slot, StreamItem, TimelineMarker, ToolKind, ToolStatus, TurnFooter,
};
use crate::tracks::ChildTimeline;

/// The session pane's side padding, which the timeline's viewport reaches past to the pane's
/// edges and keeps inside instead.
pub(super) const TIMELINE_PADDING: f32 = 16.0;

/// Upstream `ExpandableBadge`'s `marginHorizontal: -13`: a tool row reaches past the text
/// column so its icon lines up with the reply text.
const WORK_ROW_BLEED: f32 = 13.0;
/// A sent message that holds only attachments the row does not list (upstream ja
/// `composer.attachments` wording).
const SENT_ATTACHMENT: &str = "添付ファイル";
const THINKING: &str = "Thinking";

/// How a pane draws its session: the focused pane owns the active editor, its popovers and
/// keyboard shortcuts; another split pane shows the same controls backed by its own agent
/// and a composer whose toolbar targets that agent; archived panes stay passive and
/// read-only.
#[derive(Clone, Copy)]
pub(crate) enum SessionAccess<'a> {
    Focused,
    Unfocused {
        composer: &'a ComposerDraftKey,
    },
    ReadOnly,
    /// A plugin's `AgentChat`: `composer` says whether its composer has the keys, if it has one.
    Chat {
        owner: &'a ComposerDraftKey,
        composer: Option<bool>,
    },
    /// The timeline of a child that the provider runs inside the agent.
    Child {
        timeline: &'a ChildTimeline,
    },
    /// A read-only conversation from another host, keyed apart from local panes.
    Remote {
        key_prefix: &'a str,
        server_id: &'a str,
    },
}

#[derive(Clone, Copy)]
struct SessionPane<'a> {
    compact: bool,
    id: Option<u64>,
    focused: bool,
    interactive: bool,
    remote: bool,
    server_id: Option<&'a str>,
    prefix: Option<&'a str>,
    agent: &'a AgentSession,
    agent_id: &'a str,
    cwd: &'a str,
    source: &'a std::rc::Rc<stream::Source>,
    child: Option<&'a ChildTimeline>,
}

impl SessionPane<'_> {
    /// The workspace of the agent, which a plugin's chat may show from another one.
    fn workspace(self, state: &State) -> Option<&crate::state::Workspace> {
        let selected = state.selected_workspace();
        if self.remote {
            return selected;
        }
        let archived = state.history_controls.archived_tabs.get(&self.agent.id);
        let archived_in = archived.and_then(|tab| tab.workspace_id.as_ref());
        let holds = |workspace: &&crate::state::Workspace| {
            let mut agents = workspace.agents.iter();
            agents.any(|agent| agent.id == self.agent.id) || archived_in == Some(&workspace.id)
        };
        selected
            .filter(holds)
            .or_else(|| state.workspaces.iter().find(holds))
            .or(selected)
    }

    fn key(self, key: &str) -> String {
        match self.prefix {
            Some(prefix) => format!("{prefix}-{key}"),
            None => super::pane_key(self.id, key),
        }
    }
}

pub(crate) fn session_content(
    state: &State,
    agent: &AgentSession,
    t: &Theme,
    chrome: super::Chrome,
    layer: &mut Vec<El>,
    access: SessionAccess<'_>,
    pane_id: Option<u64>,
) -> El {
    let lang = state.settings.lang();
    let focused = matches!(access, SessionAccess::Focused);
    let interactive = !matches!(
        access,
        SessionAccess::ReadOnly | SessionAccess::Remote { .. }
    );
    let remote = matches!(access, SessionAccess::Remote { .. });
    let server_id = match access {
        SessionAccess::Remote { server_id, .. } => Some(server_id),
        _ => None,
    };
    let composer_owner = match access {
        SessionAccess::Unfocused { composer } => Some(composer),
        SessionAccess::Chat {
            owner,
            composer: Some(false),
        } => Some(owner),
        SessionAccess::Focused
        | SessionAccess::Chat { .. }
        | SessionAccess::ReadOnly
        | SessionAccess::Child { .. }
        | SessionAccess::Remote { .. } => None,
    };
    let child = match access {
        SessionAccess::Child { timeline } => Some(timeline),
        _ => None,
    };
    let compact = super::is_compact(chrome.window_width);
    let source = stream::Source::new(&access, agent, pane_id, compact, t);
    let session = source.session(agent, child);
    let (pane_key, pane_label, scroll_key, scroll_label) = match child {
        Some(child) => (
            "subagent-pane",
            "Subagent session",
            format!("subagent-timeline-scroll-{}", child.id),
            "Subagent timeline",
        ),
        None => (
            "session-pane",
            "Agent session",
            "timeline-scroll".to_owned(),
            "Agent timeline",
        ),
    };
    let page = state
        .timeline_pages
        .get(&agent.id)
        .filter(|_| child.is_none() && !remote);
    let status = page.map(|page| page.status()).unwrap_or_default();
    let chat = pane_id.filter(|id| crate::agent_chat::is_chat(*id));
    let entries = timeline_entries(state, agent, session, t, layer);
    let scroll_key = session.key(&scroll_key);
    let mut scroll = col()
        .key(scroll_key.clone())
        .role("log")
        .label(scroll_label)
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center()
        .scroll(ScrollSpec {
            // Static scenes have no scroll input or poll hook. Start an explicitly
            // scrolled-up scene at the top; Rune owns pinning throughout live use.
            stick_bottom: state.live_mode || !page.is_some_and(|page| page.is_away(chat)),
        })
        .child(entries);
    if remote {
        // A refreshed remote page replaces the timeline rows in place. Rune keeps the first
        // visible row while the user is scrolled up and follows the bottom while at the end.
        scroll = scroll.scroll_anchor();
    }
    let prompts = source.clone();
    scroll = scroll.on_layout_tx(move |_: &mut State, _, tx| {
        tx.live_only();
        for (id, key) in prompts.prompts() {
            prompt_preview::measure(tx, &id, &key);
        }
    });
    let has_plugins = source.has_plugins();
    if has_plugins {
        scroll = scroll.drawn_rect_into(&source.viewport);
    }
    if let Some(page) = page {
        let viewport = page.viewport.clone();
        let chats = page.chat_viewports.clone();
        let wake = state.compose.waker.clone();
        scroll = scroll.scroll_anchor().on_scroll_offset(move |pos| {
            let next = TimelineViewport::measured(pos);
            let before = match (chat, next) {
                (None, _) => viewport.replace(next),
                (Some(chat), Some(next)) => chats.borrow_mut().insert(chat, next),
                (Some(chat), None) => chats.borrow_mut().remove(&chat),
            };
            if (before != next || has_plugins)
                && let Some(wake) = &wake
            {
                wake();
            }
        });
    } else if has_plugins {
        let wake = state.compose.waker.clone();
        scroll = scroll.on_scroll_offset(move |_| {
            if let Some(wake) = &wake {
                wake();
            }
        });
    }
    // The pane's side padding sits inside the viewport, so its scroll bar runs down the pane's
    // edge as upstream's does, and the rail's gutters join it there.
    let [left, right] = (focused && interactive)
        .then(|| outline::insets(state, agent))
        .flatten()
        .unwrap_or_default();
    let scroll = scroll
        .pl(TIMELINE_PADDING + left)
        .pr(TIMELINE_PADDING + right)
        .with_scroll_bar(t);
    let mut pane = col()
        .key(session.key(pane_key))
        .role("region")
        .label(pane_label)
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .px(16.0)
        .pb(16.0)
        .gap(12.0)
        .items_center()
        .children(child.map(|child| child_header(state, child, session, t)));
    if let Some(child) = child {
        let nested = super::tracks::nested(state, (&agent.id, &child.id), pane_id, t, layer);
        return pane
            .child(scroll)
            .children(nested.map(|pill| super::content_width(row()).child(pill)));
    }
    if interactive && matches!(status, TimelineLoad::Failed | TimelineLoad::Retrying) {
        pane.push_child(history_error(
            lang,
            status == TimelineLoad::Retrying,
            t,
            false,
            agent.id.clone(),
            session.id,
        ));
    }
    if !interactive
        && status == TimelineLoad::Failed
        && page.is_some_and(|p| p.load == TimelineLoad::Idle)
    {
        let id = agent.id.clone();
        let label = tr(lang, "再試行");
        pane.push_child(super::action_button(
            session.key("timeline-retry-older"),
            label,
            label,
            true,
            t.surface2,
            t.foreground,
            move |state, _| {
                state.load_older_timeline_for(&id);
            },
        ));
    }
    let mut viewport = col()
        .key(format!("timeline-viewport-{}", agent.id))
        .self_stretch()
        .mx(-TIMELINE_PADDING)
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center()
        .child(scroll);
    if status == TimelineLoad::Loading
        && agent.timeline.is_empty()
        && composer::pending_rows(state, &agent.id).is_empty()
    {
        viewport.push_child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(history_spinner(
                    session.key("agent-initial-fill"),
                    tr(lang, "エージェントの履歴を読み込み中"),
                    t,
                )),
        );
    }
    let connected = matches!(state.connection, ConnectionStatus::Connected { .. });
    if state.live_mode && page.is_some() && !agent.timeline.is_empty() {
        let label = match status {
            _ if !connected => Some(tr(lang, "再接続中")),
            TimelineLoad::Loading => Some(tr(lang, "メッセージを更新中")),
            _ => None,
        };
        if let Some(label) = label {
            viewport.push_child(sync_status(&session, label, t));
        }
    }
    if page.is_some_and(|page| page.is_away(chat)) {
        viewport.push_child(
            el().key(session.key("scroll-to-bottom-button"))
                .pin(None, None, None, Some(16.0))
                .role("button")
                .label(tr(lang, "下にスクロール"))
                .focusable(true)
                .size(48.0, 48.0)
                .center()
                .radius(24.0)
                .fill(t.surface2)
                .shadow(2.0, 5.0, Color::BLACK.alpha(0.22))
                .on_press_tx(move |_: &mut State, tx| tx.scroll_to_bottom(&scroll_key))
                .child(icon(&icons::CHEVRON_DOWN, 24.0).color(t.foreground)),
        );
    }
    if !interactive {
        let pane = pane.child(viewport);
        if let Some(server_id) = server_id
            && let Some(cards) = permission::remote_cards(state, server_id, &agent.id, t)
        {
            return pane.child(cards);
        }
        return pane;
    }
    if focused {
        viewport = outline::attach(viewport, state, agent, t);
        if state.find.open_for(&agent.id) {
            viewport.push_child(find_panel::panel(&state.find, lang, t));
        }
    }
    if matches!(access, SessionAccess::Unfocused { .. }) && state.chat_composer_key().is_some() {
        // A plugin's chat took the keys from this conversation, which a press gives back.
        viewport = viewport.on_any_press(|state: &mut State, _, p, _| {
            if (0.0..p.w).contains(&p.x) && (0.0..p.h).contains(&p.y) {
                state.release_chat();
            }
        });
    }
    let bare = matches!(access, SessionAccess::Chat { composer: None, .. });
    if bare && let Some(facts) = state.agent_facts_line(agent) {
        let key = session.key("agent-pane-subtitle");
        pane.push_child(pane_subtitle(key, facts, t).mx(-16.0));
    }
    pane.push_child(viewport);
    let cards = if focused {
        permission::cards(state, t)
    } else {
        let workspace = match access {
            SessionAccess::Chat { owner, .. } => &owner.workspace_id,
            _ => &state.selected_workspace,
        };
        state.with_permission_target(workspace, &agent.id, || permission::cards(state, t))
    };
    if let Some(cards) = cards {
        pane.push_child(cards);
    }
    let plain = match access {
        SessionAccess::Chat { composer: None, .. } => {
            let key = session.key("parent-agent-callout");
            return pane.children(super::tracks::parent_callout(state, agent, None, key, t));
        }
        SessionAccess::Chat { owner, .. } => state.chats.plain(owner),
        _ => false,
    };
    if let Some(owner) = composer_owner {
        let pane = pane.child(super::composer::inactive_composer(
            state, owner, session.id, t, chrome, layer,
        ));
        if plain {
            return pane;
        }
        return super::composer::file_drop_zone_for_owner(
            pane,
            state,
            owner.clone(),
            session.id,
            t,
        );
    }
    let pane = pane.child(super::composer::composer(state, t, chrome, layer, pane_id));
    if plain {
        return pane;
    }
    super::composer::file_drop_zone(pane, state, t)
}

/// What plugins draw at the end of a chat on another host that has no items yet.
pub(crate) fn remote_chat_footers(
    state: &State,
    view: &crate::state::RemoteAgentView,
    key: impl Fn(&str) -> String,
    t: &Theme,
) -> Option<El> {
    super::plugin_pills::chat_footers(state, &view.server_id, &view.agent_id, key, t)
        .map(super::content_width)
}

/// Permission cards for the remote view when it has no timeline rows to render through
/// `session_content`.
pub(crate) fn remote_permission_cards(
    state: &State,
    server_id: &str,
    agent_id: &str,
    t: &Theme,
) -> Option<El> {
    permission::remote_cards(state, server_id, agent_id, t)
}

/// Upstream `PaneSubtitle`.
pub(crate) fn pane_subtitle(key: String, facts: String, t: &Theme) -> El {
    col()
        .self_stretch()
        .child(
            text(facts)
                .key(key)
                .px(12.0)
                .py(4.0)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .truncate(),
        )
        .child(el().w_full().h(1.0).fill(t.border))
}

pub(crate) fn history_spinner(key: String, label: &'static str, t: &Theme) -> El {
    spinner(key, label, 16.0, t)
}

/// Upstream `TOAST_FADE_CONFIG`. A quick read barely shows it.
const FADE_IN: &[rune::Beat] = &[rune::Beat::new(0.0).opacity(0.0), rune::Beat::new(0.14)];

/// Upstream `TimelineSyncStatus`: the shown rows are not known to be current yet.
fn sync_status(session: &SessionPane<'_>, label: &'static str, t: &Theme) -> El {
    row()
        .key(session.key("timeline-sync-status"))
        .pin(Some(0.0), Some(12.0), Some(0.0), None)
        .center()
        .sequence(rune::Sequence::new(FADE_IN))
        .child(
            crate::sidebar_archive::toast_card(t)
                .role("status")
                .label(label)
                .px(14.0)
                .py(10.0)
                .gap(8.0)
                .child(spinner(
                    session.key("timeline-sync-spinner"),
                    label,
                    18.0,
                    t,
                ))
                .child(text(label).font(type_scale::base()).color(t.foreground)),
        )
}

fn spinner(key: String, label: &'static str, size: f32, t: &Theme) -> El {
    let ring = size / 8.0;
    el().key(key)
        .role("progressbar")
        .label(label)
        .size(size, size)
        .radius(size / 2.0)
        .border(ring, t.foreground_muted.alpha(0.25))
        .child(
            icon(&icons::RUNNING_ARC, size)
                .absolute(-ring, -ring)
                .color(t.foreground_muted)
                .sequence(
                    rune::Sequence::new(super::workspace::RING_TURN)
                        .repeating()
                        .fps(30.0),
                ),
        )
}

fn history_error(
    lang: Lang,
    retrying: bool,
    t: &Theme,
    archived: bool,
    agent_id: String,
    pane_id: Option<u64>,
) -> El {
    let prefix = if archived { "archived" } else { "agent" };
    let label = if retrying {
        tr(lang, "再試行しています…")
    } else {
        tr(lang, "再試行")
    };
    let message = tr(lang, "エージェントの履歴を更新できませんでした。");
    super::content_width(
        row()
            .key(super::pane_key(
                pane_id,
                &format!("{prefix}-timeline-sync-error"),
            ))
            .role("alert")
            .label(message),
    )
    .mt(8.0)
    .px(16.0)
    .py(8.0)
    .center()
    .gap(12.0)
    .fill(t.surface1)
    .border(1.0, t.status_danger)
    .radius(16.0)
    .child(
        text(message)
            .font(type_scale::base())
            .color(t.foreground_muted)
            .shrink()
            .min_w(0.0),
    )
    .child(super::action_button(
        super::pane_key(pane_id, &format!("{prefix}-timeline-sync-retry")),
        label,
        label,
        !retrying,
        t.surface2,
        t.foreground,
        move |state, _| {
            if archived {
                state.retry_archived_timeline(&agent_id);
            } else {
                state.retry_timeline_for(&agent_id);
            }
        },
    ))
}

/// Render the selected stream, with optimistic parent sends or provider pagination.
fn timeline_entries(
    state: &State,
    agent: &AgentSession,
    session: SessionPane<'_>,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let child = session.child;
    let rows = child.map_or(&agent.timeline, |child| &child.entries);
    let open = child.map_or_else(
        || agent.turn_running(),
        |child| child.status.eq_ignore_ascii_case("running"),
    );
    let server = session
        .server_id
        .or_else(|| crate::state::displayed_host(state))
        .unwrap_or_default();
    let replaced = crate::timeline_transform::sync(state, server, session.agent_id, rows, open);
    let (prompts, pending): (&[_], _) = if child.is_some() || session.remote {
        (&[], Vec::new())
    } else {
        (
            state.prompt_index(&agent.id),
            composer::pending_rows(state, &agent.id),
        )
    };
    let mut slots = timeline::present_slots(
        rows,
        &replaced,
        prompts,
        open,
        state.settings.auto_expand_reasoning,
        state.settings.turn_display_mode,
        &state.timeline_expanded,
    );
    let mut entries = super::content_width(col().key(session.key("timeline-entries")))
        .px(8.0)
        .py(16.0);
    if let Some(child) = child {
        if child.has_older {
            let (parent, id) = (agent.id.clone(), child.id.clone());
            entries.push_child(row().w_full().center().mb(16.0).child(super::action_button(
                session.key("subagent-load-older"),
                if child.loading {
                    tr(lang, "読み込み中…")
                } else {
                    tr(lang, "以前の項目を読み込む")
                },
                tr(lang, "以前の項目を読み込む"),
                !child.loading,
                t.surface3,
                t.foreground,
                move |state, _| state.load_older_child(&parent, &id),
            )));
        } else if slots.is_empty() && child.error.is_none() {
            entries.push_child(
                text(if child.loading {
                    tr(lang, "読み込み中…")
                } else {
                    tr(lang, "タイムラインに項目がありません")
                })
                .font(type_scale::BASE)
                .color(t.foreground_muted),
            );
        }
    } else if let Some(tab) = state.history_controls.archived_tabs.get(&agent.id)
        && std::ptr::eq(&tab.session, agent)
    {
        let loading = state
            .history_controls
            .archived_reads
            .contains_key(&agent.id);
        let id = agent.id.clone();
        if tab.error.is_some() {
            entries.push_child(history_error(lang, loading, t, true, id.clone(), None));
        } else if tab.has_older
            && let Some(cursor) = tab.start_cursor.clone()
        {
            let label = if loading {
                tr(lang, "読み込み中…")
            } else {
                tr(lang, "以前の項目を読み込む")
            };
            entries.push_child(row().w_full().center().mb(16.0).child(super::action_button(
                session.key("archived-load-older"),
                label,
                label,
                !loading,
                t.surface3,
                t.foreground,
                move |state, _| state.request_archived_timeline(&id, Some(cursor.clone())),
            )));
        } else if slots.is_empty() {
            entries.push_child(
                text(if loading {
                    tr(lang, "読み込み中…")
                } else {
                    tr(lang, "タイムラインに項目がありません")
                })
                .key(session.key(if loading {
                    "archived-loading"
                } else {
                    "archived-empty"
                }))
                .font(type_scale::BASE)
                .color(t.foreground_muted),
            );
        }
    }
    if child.is_none()
        && !session.remote
        && state
            .timeline_pages
            .get(&agent.id)
            .is_some_and(|page| page.older_request.is_some())
    {
        // Use the existing top inset so toggling the spinner cannot shift the first row.
        entries.push_child(
            row()
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .no_scroll_anchor()
                .center()
                .child(history_spinner(
                    session.key("timeline-loading-older"),
                    tr(lang, "過去の履歴を読み込み中"),
                    t,
                )),
        );
    }
    let mut running = slots.pop_if(|slot| matches!(slot, Slot::Running { .. }));
    if child.is_none()
        && let Some(Slot::Running { started_ms, .. }) = &mut running
    {
        *started_ms = started_ms.or(agent.turn_started_ms);
    }
    let page = state
        .timeline_pages
        .get(&agent.id)
        .filter(|_| child.is_none() && !session.remote);
    let gaps = page.into_iter().flat_map(|page| page.gaps());
    let displayed = crate::state::displayed_host(state);
    let accounts = session
        .server_id
        .or(displayed)
        .and_then(|host| crate::accounts::listed(state, host));
    let sending = crate::accounts::signed_in(state).filter(|_| !pending.is_empty());
    let (authors, sender) = crate::accounts::authors(rows, &slots, accounts, sending);
    *session.source.authors.borrow_mut() = authors;
    session
        .source
        .register_plugins(state, session, &slots, rows);
    let mut above = slots.last().map(|slot| slot.shape(rows));
    if !slots.is_empty() {
        let stream = stream::rows(session, &slots, rows, gaps);
        let track = page.map(|_| agent);
        entries.push_child(stream::list(state, session, stream, rows, track, layer));
    }
    // Sends the daemon has not recorded yet follow the timeline (above its working indicator),
    // as upstream's optimistic user rows do.
    if !pending.is_empty() {
        push_pending_rows(&mut entries, state, &pending, sender, above, t);
        above = Some(Shape::Prompt);
    }
    if child.is_none()
        && (session.remote || !state.history_controls.archived_tabs.contains_key(&agent.id))
    {
        entries = entries.children(super::plugin_pills::chat_footers(
            state,
            session.server_id.or(displayed).unwrap_or_default(),
            session.agent_id,
            |key| session.key(key),
            t,
        ));
    }
    if let Some(slot) = running
        && let Some(item) = slot.item(rows)
    {
        let gap = above.map_or(0.0, |above| timeline::gap_between(above, slot.shape(rows)));
        entries.push_child(
            col()
                .key(session.key(&stream::row_key(&slot, rows)))
                .w_full()
                .mt(gap)
                .child(stream_item(state, &item, None, t, layer, session)),
        );
    }
    entries
}

fn child_header(state: &State, child: &ChildTimeline, session: SessionPane<'_>, t: &Theme) -> El {
    let lang = state.settings.lang();
    let parent = session.agent.id.clone();
    let mut agents = state.visible_workspaces().flat_map(|ws| &ws.agents);
    let listed = agents.any(|agent| agent.id == parent);
    let mut header = super::content_width(col()).pt(12.0).gap(8.0).child(
        row()
            .w_full()
            .center_y()
            .gap(8.0)
            .children(listed.then(|| {
                super::icon_button(
                    session.key("subagent-back"),
                    &icons::ARROW_LEFT,
                    tr(lang, "親エージェントに戻る"),
                    28.0,
                    metrics::ICON_MD,
                    t.foreground,
                    t,
                )
                .on_press(move |state: &mut State| state.open_listed_agent(&parent))
            }))
            .child(
                col()
                    .shrink()
                    .min_w(0.0)
                    .child(
                        text(child.title.clone())
                            .key(session.key("subagent-title"))
                            .font(type_scale::BASE_MEDIUM)
                            .color(t.foreground)
                            .truncate()
                            .help(child.title.clone()),
                    )
                    .child(
                        text(crate::tracks::status_label(lang, child.status))
                            .key(session.key("subagent-status"))
                            .font(type_scale::META)
                            .color(t.foreground_muted),
                    ),
            ),
    );
    if let Some(error) = &child.error {
        header.push_child(
            text(error.clone())
                .key(session.key("subagent-timeline-error"))
                .role("alert")
                .w_full()
                .wrap_anywhere()
                .font(type_scale::SM)
                .color(t.status_danger),
        );
    }
    header
}

/// Messages sent to the agent that its timeline does not show yet, as user rows. The first
/// names its author, when there is one to name.
fn push_pending_rows(
    entries: &mut El,
    state: &State,
    pending: &[PendingRow<'_>],
    mut author: Option<paseo_protocol::UserMessageAuthor>,
    above: Option<Shape>,
    t: &Theme,
) {
    let mut gap = above.map_or(0.0, |above| match above {
        Shape::Prompt => 4.0,
        _ => 16.0,
    });
    for row in pending {
        let (body, media) = composer::prompt_display(row.text, row.attachments);
        let displayed = crate::state::displayed_host(state).map(str::to_owned);
        let server_id = displayed.as_deref();
        let attachments: Vec<El> = media
            .iter()
            .map(|attachment| super::composer::sent_attachment(state, attachment, server_id, t))
            .collect();
        entries.push_child(
            col()
                .key(format!("pending-message-{}", row.id))
                .role("article")
                .label(format!("You: {body}"))
                .w_full()
                .pt(gap)
                .children(author.take().map(|author| {
                    let key = format!("pending-message-{}-author", row.id);
                    author_line(state, key, server_id, &author, t)
                }))
                .child(user_bubble(state, None, &body, attachments, ("", None), t)),
        );
        gap = 4.0;
    }
}

/// Who wrote the prompt below it.
fn author_line(
    state: &State,
    key: String,
    server_id: Option<&str>,
    author: &paseo_protocol::UserMessageAuthor,
    t: &Theme,
) -> El {
    let account = (author.account_id.as_str(), author.label.as_str());
    let revision = author.avatar_revision.as_value().map(String::as_str);
    row()
        .key(key)
        .w_full()
        .h(28.0)
        .justify_end()
        .center_y()
        .gap(6.0)
        .child(super::accounts::avatar(
            state,
            server_id.unwrap_or_default(),
            account,
            revision,
            18.0,
        ))
        .child(
            text(author.label.clone())
                .shrink()
                .truncate()
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
}

/// Upstream `UserMessage`'s bubble: a right-aligned `surface3` bubble whose top-right corner is
/// nearly square, holding the message's images and files (`media`) above its text. A message
/// with neither text nor anything listed reads as an attachment, never as an empty bubble.
fn user_bubble(
    state: &State,
    sent: Option<(&str, String)>,
    body: &str,
    media: Vec<El>,
    (query, active): (&str, Option<usize>),
    t: &Theme,
) -> El {
    let has_text = !body.is_empty();
    let mut bubble = col()
        .shrink()
        .min_w(0.0)
        .padding(16.0)
        .corners([16.0, 2.0, 16.0, 16.0])
        .fill(t.surface3);
    let mut content = col();
    if media.is_empty() && !has_text {
        content.push_child(
            text(tr(state.settings.lang(), SENT_ATTACHMENT))
                .font(type_scale::content())
                .color(t.foreground_muted),
        );
    }
    if !media.is_empty() {
        content.push_child(
            row()
                .flex_wrap()
                .gap(8.0)
                .mb(if has_text { 8.0 } else { 0.0 })
                .children(media),
        );
    }
    if has_text {
        content.push_child(
            highlights::user(body, query, active, t)
                .font(type_scale::content())
                .color(t.foreground)
                .wrap()
                .selectable(true),
        );
    }
    if let Some((id, body_key)) = sent {
        prompt_preview::append(&mut bubble, content, state, id, body_key, t);
    } else {
        bubble.push_child(content);
    }
    row().w_full().justify_end().child(bubble)
}

/// A draft's prompt while its agent is being created (upstream `useDraftTimeline`): the user
/// bubble, with the attachments it was sent with, the created agent's timeline then replaces.
pub(super) fn pending_prompt(state: &State, creation: &Creation, t: &Theme) -> El {
    let (body, media) = composer::prompt_display(&creation.prompt, &creation.attachments);
    let displayed = crate::state::displayed_host(state).map(str::to_owned);
    let server_id = displayed.as_deref();
    let attachments: Vec<El> = media
        .iter()
        .map(|attachment| super::composer::sent_attachment(state, attachment, server_id, t))
        .collect();
    let accounts = server_id.and_then(|host| crate::accounts::listed(state, host));
    let me = crate::accounts::signed_in(state);
    let (_, author) = crate::accounts::authors(&[], &[], accounts, me);
    super::content_width(
        col()
            .key("draft-pending-prompt")
            .role("article")
            .label(format!("You: {body}")),
    )
    .px(8.0)
    .py(16.0)
    .children(author.map(|author| {
        let key = "draft-pending-prompt-author".to_owned();
        author_line(state, key, server_id, &author, t)
    }))
    .child(user_bubble(state, None, &body, attachments, ("", None), t))
}

/// Draws one stream item. `run` is where a run of calls sits in the timeline's rows.
fn stream_item(
    state: &State,
    item: &StreamItem<'_>,
    run: Option<Range<usize>>,
    t: &Theme,
    layer: &mut Vec<El>,
    session: SessionPane<'_>,
) -> El {
    match item {
        StreamItem::User(entry) => {
            let key = session.key(&prompt_preview::content_key(entry));
            session.source.measure_prompt(&entry.id, &key);
            user_message(state, entry, key, t, layer, session)
        }
        StreamItem::Assistant {
            entry,
            streaming,
            footer_below,
        } => assistant_message(
            state,
            entry,
            session.server_id,
            (session.workspace(state), session.cwd),
            *streaming,
            *footer_below,
            t,
        ),
        StreamItem::Summary {
            key,
            folded,
            expanded,
        } => col()
            .key(key.clone())
            .self_stretch()
            .mx(-WORK_ROW_BLEED)
            .child(work_header(
                key,
                None,
                &icons::WRENCH,
                timeline::turn_summary(state.settings.lang(), folded),
                None,
                WorkState {
                    lang: state.settings.lang(),
                    expanded: *expanded,
                    reasoning: false,
                    failed: false,
                    running: false,
                    borderless: true,
                },
                t,
            )),
        StreamItem::Work {
            run: calls,
            thinking,
        } => {
            let start = run.map_or(0, |run| run.start);
            work_run(state, calls, start, *thinking, t, session)
        }
        StreamItem::Todo(entry) => todo_row(state, entry, t),
        StreamItem::Plugin(entry) => plugin_row(state, session, entry, t),
        StreamItem::Notice(entry) => notice_row(entry, t),
        StreamItem::Marker(entry) => marker_row(state, entry, t),
        StreamItem::Footer(footer) => turn_footer(state, footer, t, layer, session),
        StreamItem::Running { key, started_ms } => {
            running_indicator(state, key, *started_ms, t, layer, session)
        }
    }
}

/// When a prompt was sent, as upstream's hover row shows it (`formatMessageTimestamp`): on the
/// user's wall clock against a daemon; mock scenes show their fixed time, as they have no clock.
fn message_time(entry: &TimelineEntry, live_mode: bool) -> Option<String> {
    let timestamp = entry.timestamp.as_deref()?;
    if !live_mode {
        return Some(entry.time.clone()).filter(|time| !time.is_empty());
    }
    let sent = iso_millis(timestamp)?;
    Some(calendar_label(sent, now_millis()))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn calendar_label(timestamp: i64, now: i64) -> String {
    crate::locale_time::format_prompt_timestamp(timestamp, now)
}

#[test]
fn completion_label_includes_calendar_context() {
    let at = 1_800_000_000_000;
    let today = calendar_label(at, at);
    let recent = calendar_label(at, at + 2 * 86_400_000);
    assert!(recent.ends_with(&today) && recent.len() > today.len());
    assert!(calendar_label(at, at + 8 * 86_400_000).contains('年'));
}

enum PeerTarget {
    Workspace(String),
    Archived(Box<crate::state::HistoryEntry>),
    Remote(String),
}

struct PeerSender {
    label: String,
    target: Option<(PeerTarget, String)>,
}

fn archived_peer<'a>(state: &'a State, id: &str) -> Option<&'a crate::state::HistoryEntry> {
    [&state.history_controls.archived, &state.history]
        .into_iter()
        .find_map(|history| match history {
            crate::state::HistoryState::Loaded(rows) => {
                rows.iter().find(|row| row.archived && row.agent_id == id)
            }
            _ => None,
        })
}

/// An agent that is not in the lists, once its host answered.
pub(super) fn lookup_peer(
    state: &State,
    server: &str,
    id: &str,
) -> Option<crate::state::HistoryEntry> {
    use crate::state::PeerLookup;
    let mut cache = state.peer_senders.borrow_mut();
    let key = (server.to_owned(), id.to_owned());
    if let Some(lookup) = cache.get(&key) {
        return match lookup {
            PeerLookup::Pending | PeerLookup::Failed => None,
            PeerLookup::Resolved(row) => row.as_deref().cloned(),
        };
    }
    if state.is_connected() {
        state
            .bridge_commands
            .as_ref()?
            .send(crate::bridge::BridgeCommand::FetchPeer {
                server_id: server.to_owned(),
                agent_id: id.to_owned(),
            })
            .ok()?;
        cache.insert(key, PeerLookup::Pending);
    }
    None
}

#[cfg(test)]
pub(crate) fn peer_provider_for_test(state: &State, entry: &TimelineEntry) -> Option<String> {
    Some(peer_sender(state, entry, None)?.target?.1)
}

fn peer_sender(
    state: &State,
    entry: &TimelineEntry,
    displayed_server: Option<&str>,
) -> Option<PeerSender> {
    let sender = entry.sender.as_ref()?;
    let id = sender.id.as_str();
    let local = crate::state::displayed_host(state);
    let host = sender.server_id.as_deref().or(displayed_server).or(local);
    let fetched;
    let mut name = None;
    let target = if host == local {
        if let Some((workspace, agent)) = state.workspaces.iter().find_map(|workspace| {
            workspace
                .agents
                .iter()
                .find(|agent| agent.id == id)
                .map(|agent| (workspace, agent))
        }) {
            name = (!agent.title_is_placeholder).then_some(agent.title.as_str());
            (!state.pending_archives.contains_key(id)).then(|| {
                (
                    PeerTarget::Workspace(workspace.id.clone()),
                    agent.provider.as_str(),
                )
            })
        } else {
            fetched = archived_peer(state, id)
                .cloned()
                .or_else(|| lookup_peer(state, local?, id));
            fetched.as_ref().map(|row| {
                name = Some(row.title.as_str());
                (
                    PeerTarget::Archived(Box::new(row.clone())),
                    row.provider.as_str(),
                )
            })
        }
    } else {
        // Remote directories are keyed by server. Never borrow a local namesake.
        let server = host.filter(|server| {
            state.connected_hosts.iter().any(|host| {
                host.server_id.as_option().is_some_and(|id| id == server)
                    && host.enabled
                    && host.status == paseo_protocol::HostStatus::Online
            })
        });
        if let Some(server) = server {
            let agent = state
                .schedules
                .hosts
                .get(server)
                .and_then(|host| host.agents.as_ref()?.get(id));
            let provider = if let Some((title, provider)) = agent {
                name = Some(title.as_str());
                provider.as_str()
            } else {
                fetched = lookup_peer(state, server, id);
                name = fetched.as_ref().map(|row| row.title.as_str());
                fetched.as_ref().map_or("", |row| row.provider.as_str())
            };
            Some((PeerTarget::Remote(server.into()), provider))
        } else {
            None
        }
    };
    let name = name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            sender
                .title
                .as_deref()
                .filter(|name| !name.trim().is_empty())
        })
        .unwrap_or(id);
    Some(PeerSender {
        label: trf(state.settings.lang(), "{0} から送信", &[name]),
        target: target.map(|(target, provider)| (target, provider.to_owned())),
    })
}

/// Rewind eligibility for one pane's agent. Mirrors `State::rewind_modes`, which reads the
/// selected agent. The child-timeline check is not needed here: a focused pane showing a child
/// returns before its parent timeline entries are built.
/// Split panes use this pane-scoped rewind menu: eligibility and pending state come from the
/// pane's own agent, and choosing an item focuses the pane before `rewind_prompt` runs so the
/// action targets that agent. The unsplit focused pane keeps `turn_actions::rewind_menu`.
fn pane_rewind_menu(
    state: &State,
    agent: &AgentSession,
    entry: &TimelineEntry,
    session: SessionPane<'_>,
    t: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    use crate::state::turn_overlay::TurnOverlay;
    use paseo_protocol::AgentRewindMode;
    let lang = state.settings.lang();
    let rewind = tr(lang, "このメッセージに巻き戻す");
    let modes = state.rewind_modes_of(agent, entry);
    if modes.is_empty() {
        return None;
    }
    let key = session.key(&format!("timeline-entry-{}-rewind", entry.id));
    let open = matches!(&state.turn_overlay, TurnOverlay::Rewind(active) if active == &key);
    let pending = state
        .pending_rewinds
        .get(&agent.id)
        .map(|request| request.mode);
    let mut button = pane_action_trigger(key.clone(), rewind, &icons::ROTATE_CCW_CLOCK, open, t);
    if pending.is_some() {
        button = button.disabled(true).opacity(0.5);
    } else {
        let id = key.clone();
        button = button.on_press(move |state: &mut State| {
            state.turn_overlay = if open {
                TurnOverlay::Closed
            } else {
                TurnOverlay::Rewind(id.clone())
            };
        });
        if !open {
            button = button.help(rewind).help_above().help_delay(0.25);
        }
    }
    let agent_id = agent.id.clone();
    let mut menu = Menu::new(format!("{key}-menu"))
        .label(rewind)
        .trigger(button)
        .open(open)
        .min_width(248.0)
        .placement(Placement::BottomEnd)
        .on_close(move |state: &mut State| {
            if !state.pending_rewinds.contains_key(&agent_id) {
                state.turn_overlay.dismiss();
            }
        });
    if open {
        menu = menu.item(MenuItem::new(tr(lang, "この操作は元に戻せません")).disabled(true));
        for mode in modes {
            let (suffix, label) = match mode {
                AgentRewindMode::Conversation => ("conversation", tr(lang, "会話を巻き戻す")),
                AgentRewindMode::Files => ("files", tr(lang, "ファイルを巻き戻す")),
                AgentRewindMode::Both => ("both", tr(lang, "会話とファイルを巻き戻す")),
            };
            let (agent_id, id) = (agent.id.clone(), entry.id.clone());
            let pane_id = session.id;
            let mut item = MenuItem::new(label)
                .key(format!("{key}-{suffix}"))
                .disabled(pending.is_some())
                .on_select(move |state: &mut State| {
                    if let Some(pane_id) = pane_id {
                        state.focus_pane(pane_id);
                    }
                    state.rewind_prompt_of(&agent_id, &id, mode);
                });
            if pending == Some(mode) {
                item = item.lead(synced_loader(lang, metrics::ICON_SM, t.foreground));
            }
            menu = menu.item(item);
        }
    }
    Some(menu.build(&theme::kit(t.dark), layer))
}

/// Rewind menu for the remote agent view: eligibility comes from the peer host's advertised
/// features and the agent snapshot's capabilities; choosing an item sends
/// `RewindRemoteAgent` to that host.
fn remote_rewind_menu(
    state: &State,
    entry: &TimelineEntry,
    t: &Theme,
    layer: &mut Vec<El>,
    session: SessionPane<'_>,
) -> Option<El> {
    use crate::state::turn_overlay::TurnOverlay;
    use paseo_protocol::AgentRewindMode;
    let lang = state.settings.lang();
    let rewind = tr(lang, "このメッセージに巻き戻す");
    let server_id = session.server_id?;
    let view = state.remote_view(server_id, &session.agent.id)?;
    let modes = state.remote_rewind_modes(view, entry);
    if modes.is_empty() {
        return None;
    }
    let key = session.key(&format!("timeline-entry-{}-rewind", entry.id));
    let open = matches!(&state.turn_overlay, TurnOverlay::Rewind(active) if active == &key);
    let target = view.key();
    let pending = state.remote_rewinds.get(&target);
    let pending = pending.map(|request| request.mode);
    let mut button = pane_action_trigger(key.clone(), rewind, &icons::ROTATE_CCW_CLOCK, open, t);
    if pending.is_some() {
        button = button.disabled(true).opacity(0.5);
    } else {
        let id = key.clone();
        button = button.on_press(move |state: &mut State| {
            state.turn_overlay = if open {
                TurnOverlay::Closed
            } else {
                TurnOverlay::Rewind(id.clone())
            };
        });
        if !open {
            button = button.help(rewind).help_above().help_delay(0.25);
        }
    }
    let closing = target.clone();
    let mut menu = Menu::new(format!("{key}-menu"))
        .label(rewind)
        .trigger(button)
        .open(open)
        .min_width(248.0)
        .placement(Placement::BottomEnd)
        .on_close(move |state: &mut State| {
            if !state.remote_rewinds.contains_key(&closing) {
                state.turn_overlay.dismiss();
            }
        });
    if open {
        menu = menu.item(MenuItem::new(tr(lang, "この操作は元に戻せません")).disabled(true));
        for mode in modes {
            let (suffix, label) = match mode {
                AgentRewindMode::Conversation => ("conversation", tr(lang, "会話を巻き戻す")),
                AgentRewindMode::Files => ("files", tr(lang, "ファイルを巻き戻す")),
                AgentRewindMode::Both => ("both", tr(lang, "会話とファイルを巻き戻す")),
            };
            let (id, target) = (entry.id.clone(), target.clone());
            let mut item = MenuItem::new(label)
                .key(format!("{key}-{suffix}"))
                .disabled(pending.is_some())
                .on_select(move |state: &mut State| {
                    state.rewind_remote_prompt((&target.0, &target.1), &id, mode);
                });
            if pending == Some(mode) {
                item = item.lead(synced_loader(lang, metrics::ICON_SM, t.foreground));
            }
            menu = menu.item(item);
        }
    }
    Some(menu.build(&theme::kit(t.dark), layer))
}

fn pane_action_trigger(
    key: String,
    label: &str,
    glyph: &'static Icon,
    open: bool,
    t: &Theme,
) -> El {
    const BUTTON: f32 = metrics::ICON_SM + 8.0;
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .expanded(open)
        .size(BUTTON, BUTTON)
        .center()
        .hover_group()
        .child(
            icon(glyph, metrics::ICON_SM)
                .color(if open {
                    t.foreground
                } else {
                    t.foreground_muted
                })
                .group_color(t.foreground),
        )
}

/// Upstream `UserMessage`: the prompt's images and text in its bubble, over a trailing row that
/// shows its time and available actions while the message is hovered.
fn user_message(
    state: &State,
    entry: &TimelineEntry,
    body_key: String,
    t: &Theme,
    layer: &mut Vec<El>,
    session: SessionPane<'_>,
) -> El {
    let lang = state.settings.lang();
    let live_mode = state.live_mode;
    let displayed = crate::state::displayed_host(state).map(str::to_owned);
    let server_id = session.server_id.or(displayed.as_deref());
    let mut trailing = row()
        .key(format!("timeline-entry-{}-trailing", entry.id))
        .w_full()
        .h(24.0_f32.max(type_scale::meta().line_height))
        .mt(8.0)
        .gap(8.0)
        .center_y()
        .justify_end()
        .group_opacity(0.0, 1.0);
    if let Some(time) = message_time(entry, live_mode) {
        trailing.push_child(
            text(time)
                .font(type_scale::meta())
                .color(t.foreground_muted),
        );
    }
    let media: Vec<El> = entry
        .images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            let path = image.path.clone();
            let key = composer::message_image_key(server_id, &image.path);
            let owned_server = server_id.map(str::to_owned);
            super::composer::image_thumbnail(lang, state.compose.message_thumbnails.get(&key), t)
                .key(format!("timeline-entry-{}-image-{index}", entry.id))
                .role("button")
                .focusable(true)
                .label(image.file_name.clone())
                .on_press(move |state: &mut State| {
                    composer::open_message_image(state, owned_server.as_deref(), path.clone())
                })
        })
        .chain(
            entry
                .sent_id()
                .and_then(|id| state.compose.recorded_attachments.get(id))
                .into_iter()
                .flatten()
                .map(|attachment| {
                    super::composer::sent_attachment(state, attachment, server_id, t).key(format!(
                        "timeline-entry-{}-attachment-{}",
                        entry.id, attachment.id
                    ))
                }),
        )
        .collect();
    trailing.push_child(message_copy_button(
        state,
        format!("timeline-entry-{}-copy", entry.id),
        tr(lang, "メッセージをコピー"),
        &entry.body,
        t,
    ));
    if session.child.is_none() && (session.interactive || session.remote) {
        // Split panes keep one pane-scoped menu across the focus swap; the unsplit focused
        // pane keeps the shared menu that targets the selected agent. The remote view uses
        // the peer host's capabilities and sends its rewind to that host.
        let menu = if session.remote {
            remote_rewind_menu(state, entry, t, layer, session)
        } else if session.focused && session.id.is_none() {
            turn_actions::rewind_menu(state, entry, t, layer)
        } else {
            pane_rewind_menu(state, session.agent, entry, session, t, layer)
        };
        if let Some(button) = menu {
            trailing.push_child(button);
        }
    }
    let sender = peer_sender(state, entry, session.server_id);
    let mut message = col()
        .key(format!("timeline-entry-{}", entry.id))
        .role("article")
        .label(format!(
            "{}: {}",
            sender.as_ref().map_or("You", |peer| peer.label.as_str()),
            entry.body
        ))
        .w_full()
        .hover_group();
    if let Some(sender) = sender {
        let label = text(sender.label.clone())
            .shrink()
            .truncate()
            .font(type_scale::meta())
            .color(t.foreground_muted);
        let control = if let Some((target, provider)) = sender.target {
            let id = entry.sender.as_ref().unwrap().id.as_str().to_owned();
            let host = match &target {
                PeerTarget::Remote(server) => Some(server.as_str()),
                PeerTarget::Workspace(_) | PeerTarget::Archived(_) => {
                    crate::state::displayed_host(state)
                }
            };
            let glyph = crate::plugin_icons::agent_provider_glyph(
                &provider,
                host,
                16.0,
                t.foreground_muted,
            );
            row()
                .key(format!("{body_key}-sender"))
                .role("button")
                .label(sender.label)
                .focusable(true)
                .shrink()
                .center_y()
                .gap(4.0)
                .child(glyph)
                .child(label)
                .on_press(move |state: &mut State| {
                    // The message may be in a chat on a plugin's page.
                    state.page = crate::state::Page::Workspace;
                    match &target {
                        PeerTarget::Workspace(workspace) => {
                            crate::state::select_agent(state, workspace, &id)
                        }
                        PeerTarget::Archived(row) => {
                            crate::internal_link::open_archived(state, row);
                        }
                        PeerTarget::Remote(server) => {
                            crate::sidebar_actions::open_peer_link(state, server, &id)
                        }
                    }
                })
        } else {
            label
        };
        message.push_child(row().w_full().justify_end().mb(4.0).child(control));
    }
    if let Some(author) = session.source.authors.borrow().get(&entry.id) {
        let key = format!("timeline-entry-{}-author", entry.id);
        message.push_child(author_line(state, key, server_id, author, t));
    }
    message
        .child(user_bubble(
            state,
            Some((&entry.id, body_key)),
            &entry.body,
            media,
            state.find_marks(entry),
            t,
        ))
        .child(trailing)
}

/// A digest of a reply's text for its memo. The whole text is hashed: a projection can replace
/// a folded row's middle with other text of the same length, and hashing is cheap next to the
/// Markdown parse a stale version would skip.
fn body_digest(body: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

mod markdown;
pub(crate) use markdown::math_changed;
mod prompt_preview;

/// Upstream `AssistantMessage`: the reply's Markdown, unboxed, 12 above and below (none below
/// when a turn footer follows). Built once per version of the text.
/// Markdown with the links, images and frames of a reply.
struct Prose<'a> {
    /// Keys what the frames draw.
    id: &'a str,
    reply_id: u64,
    source: &'a str,
    server: Option<&'a str>,
    /// Where relative links and images are.
    cwd: &'a str,
    /// The workspace of the agent whose reply it is.
    workspace: Option<&'a str>,
    /// Whether it is a file, whose images may be anywhere in the workspace.
    file: bool,
    /// What the find panel looks for.
    find: (&'a str, Option<usize>),
    streaming: bool,
    controls: (Option<u64>, Option<usize>),
    references: Option<crate::forge_url::References>,
}

fn prose(state: &State, prose: Prose<'_>, t: &Theme) -> El {
    let Prose {
        id,
        reply_id,
        source,
        server,
        cwd,
        workspace: home,
        file,
        find: (query, active),
        streaming,
        controls,
        references,
    } = prose;
    let lang = state.settings.lang();
    let kit = theme::kit(t.dark);
    let (ink, hover) = (t.foreground_muted, t.interaction_highlight);
    let reply = id.to_owned();
    // Source highlights give linked and unlinked code the same rounded chip.
    let body = crate::markdown_html::to_markdown(source);
    let chips: Vec<_> = file_links::inline_code_ranges(&body)
        .into_iter()
        .enumerate()
        .map(|(index, range)| {
            let chip = Highlight::new()
                .bg(t.surface2)
                .pad(4.0)
                .radius(3.0)
                .vpad(1.0)
                .key(format!("code-chip-{id}-{index}"));
            (range, chip)
        })
        .collect();
    let workspace = state.selected_workspace().map(|w| w.path.clone());
    let (root, base) = match workspace.as_deref().filter(|_| file) {
        Some(root) => (root, Some(cwd)),
        None => (cwd, None),
    };
    let images = &state.compose.markdown_images;
    let resolve = images.resolver_from(reply_id, server, root, base, state);
    let link_host = server.map(str::to_owned);
    let link_cwd = (!cwd.trim().is_empty()).then(|| std::path::PathBuf::from(cwd));
    let link_help_cwd = link_cwd.clone();
    let (menu_host, menu_cwd) = (link_host.clone(), link_cwd.clone());
    let link_home = home.map(str::to_owned);
    let menu_home = link_home.clone();
    let markdown = Markdown::new(body.to_string())
        .images(resolve)
        .highlights(highlights::assistant(&body, query, active, t, chips))
        .streaming(streaming)
        .hard_breaks(true)
        .selectable(true)
        .copy_source(true)
        .on_link_tx(move |state: &mut State, url: &str, _: &mut Tx| {
            crate::sidebar_actions::enter_link_workspace(state, link_home.as_deref(), url);
            crate::sidebar_actions::open_timeline_link_at(
                state,
                link_host.as_deref(),
                url,
                link_cwd.as_deref(),
            );
        })
        .on_link_secondary(move |state: &mut State, url: &str, point, _: &mut Tx| {
            let (host, cwd) = (menu_host.clone(), menu_cwd.clone());
            crate::link_menu::open(state, host, url, cwd, menu_home.clone(), point);
        })
        .link_help(move |target| {
            file_links::file_link_help_at(
                workspace.as_deref(),
                link_help_cwd.as_deref().and_then(std::path::Path::to_str),
                target,
            )
        })
        .code_link(t.accent_bright, file_links::inline_code_target)
        .text_links(references.clone(), move |run: &str| {
            file_links::prose_links(run, references.as_ref())
        })
        .code_frame(move |card, frame| code_card(card, frame, &reply, ink, hover, lang))
        .code_frame_key((lang == Lang::En, t.dark, theme::appearance_revision(), id));
    let markdown = markdown::frames(markdown, reply_id, controls, lang, *t);
    render_reply(markdown, t, &kit, (&body, query, active))
}

/// A Markdown file with its front matter, whose relative links and images are in `directory`.
pub(super) fn document(state: &State, key: String, source: &str, directory: &str, t: &Theme) -> El {
    let reply_id = body_digest(&key);
    let controls = markdown::version(state, reply_id);
    let references = crate::sidebar_actions::forge_references(state.selected_workspace());
    let server = crate::state::displayed_host(state);
    let version = (
        (controls, state.settings.lang() == Lang::En),
        references.clone(),
        rune_kit::math::version(&key),
        (
            server,
            directory,
            state.compose.markdown_images.version(reply_id),
        ),
        state.selected_workspace().map(|w| w.path.as_str()),
        body_digest(source),
        t.dark,
        theme::appearance_revision(),
    );
    memo(key.clone(), version, || {
        rune_kit::math::collect(&key, || {
            let (entries, source) = crate::front_matter::split(source);
            let body = Prose {
                id: &key,
                reply_id,
                source,
                server,
                cwd: directory,
                workspace: None,
                file: true,
                find: ("", None),
                streaming: false,
                controls,
                references,
            };
            let mut document = col().w_full().gap(24.0);
            if !entries.is_empty() {
                document.push_child(front_matter(entries, t));
            }
            document.child(prose(state, body, t))
        })
    })
}

fn front_matter(entries: Vec<(String, String)>, t: &Theme) -> El {
    let rows = entries
        .into_iter()
        .enumerate()
        .map(|(index, (key, value))| {
            let cell = |value: String, font, color| {
                let value = text(value).font(font).color(color).selectable(true).wrap();
                col().px(12.0).py(8.0).child(value)
            };
            let key = cell(key, type_scale::code(), t.foreground_muted);
            let value = cell(value, type_scale::base(), t.foreground);
            let row = row()
                .w_full()
                .items_stretch()
                .child(key.w_frac(0.3).max_w(180.0).fill(t.surface2))
                .child(value.grow(1.0).shrink().min_w(0.0));
            if index == 0 {
                row
            } else {
                row.border_sides([1.0, 0.0, 0.0, 0.0], t.border)
            }
        });
    col()
        .key("markdown-front-matter")
        .w_full()
        .radius(8.0)
        .border(1.0, t.border)
        .clip_rounded(8.0)
        .children(rows)
}

fn assistant_message(
    state: &State,
    entry: &TimelineEntry,
    server_id: Option<&str>,
    (workspace, cwd): (Option<&crate::state::Workspace>, &str),
    streaming: bool,
    footer_below: bool,
    t: &Theme,
) -> El {
    let references = crate::sidebar_actions::forge_references(workspace);
    let home = workspace
        .filter(|_| server_id.is_none())
        .map(|w| w.id.as_str());
    let workspace = workspace.map(|w| w.path.as_str());
    let key = format!("timeline-entry-{}", entry.id);
    let lang = state.settings.lang();
    let reply_id = body_digest(&key);
    let controls = markdown::version(state, reply_id);
    let cwd = if cwd.trim().is_empty() {
        workspace.unwrap_or_default()
    } else {
        cwd
    };
    let displayed = crate::state::displayed_host(state).map(str::to_owned);
    let server = server_id.or(displayed.as_deref());
    let images = &state.compose.markdown_images;
    let (query, active) = state.find_marks(entry);
    let version = (
        (controls, lang == Lang::En),
        (body_digest(query), active, references.clone()),
        rune_kit::math::version(&key),
        (server, cwd, images.version(reply_id)),
        (workspace, home),
        body_digest(&entry.body),
        streaming,
        footer_below,
        t.dark,
        theme::appearance_revision(),
    );
    // The memo keys what it returns with its id: the row's key.
    memo(key.clone(), version, || {
        rune_kit::math::collect(&key, || {
            let markdown = Prose {
                id: &entry.id,
                reply_id,
                source: &entry.body,
                server,
                cwd,
                workspace: home,
                file: false,
                find: (query, active),
                streaming,
                controls,
                references,
            };
            col()
                .role("article")
                .label(format!("{} message", entry.title))
                .w_full()
                .pt(12.0)
                .pb(if footer_below { 0.0 } else { 12.0 })
                .child(prose(state, markdown, t))
        })
    })
}

fn render_reply(
    markdown: Markdown,
    t: &Theme,
    kit: &rune_kit::Kit,
    (body, query, active): (&str, &str, Option<usize>),
) -> El {
    // The frame paints the full-height rule, including the vertical padding.
    let style = theme::markdown_style(t, kit)
        .quote(t.surface2, 0.0, 20.0, t.foreground.alpha(0.8))
        .inline_code_bg(Color::TRANSPARENT);
    let (bg, fg) = theme::code_colors(t, t.surface2);
    if t.dark || bg == t.surface2 {
        return markdown.render(&style);
    }

    // Rune bakes prose ink into context rows before calling diff_frame. Render just
    // this fence with a local text colour, keeping Rune's row styling and selection.
    let diff_style = style.clone().text(fg).code_margin(0.0, 0.0);
    let target = highlights::diff_target(body, query, active);
    let query = query.to_owned();
    let t = *t;
    markdown
        .diff_frame(move |_, frame| {
            // A delimiter longer than any embedded run keeps patch contents literal.
            let longest = frame
                .source
                .split(|c| c != '~')
                .map(str::len)
                .max()
                .unwrap_or(0);
            let fence = "~".repeat(3.max(longest + 1));
            let source = format!("{fence}diff\n{}\n{fence}", frame.source);
            let local = target
                .filter(|(index, _)| *index == frame.index)
                .map(|(_, hit)| hit);
            let marks = highlights::assistant(&source, &query, local, &t, Vec::new());
            Markdown::new(source)
                .highlights(marks)
                .selectable(true)
                .render(&diff_style)
                .key("card")
        })
        .render(&style)
}

#[test]
fn dracula_light_diff_context_keeps_prose_separate() {
    use crate::preferences::SyntaxThemeId;
    use rune::{Env, Runtime};

    let original = theme::appearance();
    theme::install_appearance(theme::Appearance {
        syntax_theme: SyntaxThemeId::Dracula,
        ..original
    });
    for lang in ["diff", "patch"] {
        let mut rt = Runtime::new(
            lang,
            |lang, _| {
                let md = Markdown::new(format!("Prose\n\n```{lang}\n context\n```"));
                render_reply(md, theme::theme(false), &theme::kit(false), ("", "", None))
            },
            (480.0, 200.0),
            Env::new(false, 1.0),
        );
        rt.set_srgb_blend(false);
        rt.frame(0.0);
        for ink in [
            theme::theme(false).foreground,
            rune::color::hex("#f8f8f2").unwrap(),
        ] {
            assert!(
                rt.instances
                    .iter()
                    .any(|i| i.fill == [ink.r, ink.g, ink.b, ink.a]),
                "{lang} missing {ink:?}"
            );
        }
    }
    theme::install_appearance(original);
}

/// A fenced code block with upstream's `BlockCopyButton`: a copy icon at its top right that
/// shows while the block is hovered.
fn code_card(
    card: El,
    frame: &CodeFrame<'_>,
    reply: &str,
    ink: Color,
    hover: Color,
    lang: Lang,
) -> El {
    let source = frame.source.trim_end_matches('\n').to_owned();
    col()
        .key(format!("code-{reply}-{}", frame.index))
        .w_full()
        .hover_group()
        .child(card)
        .child(
            el().key(format!("code-copy-{reply}-{}", frame.index))
                .role("button")
                .label(tr(lang, "コードをコピー"))
                .help(tr(lang, "コピー"))
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(6.0)
                .hover_fill(hover)
                .pin(None, Some(6.0), Some(6.0), None)
                .group_opacity(0.0, 1.0)
                .on_press_tx(move |_: &mut State, tx: &mut Tx| tx.copy(source.clone()))
                .child(icon(&icons::COPY, metrics::ICON_SM).color(ink)),
        )
}

/// Upstream `getToolCallIconName`.
fn tool_icon(entry: &TimelineEntry) -> &'static Icon {
    let Some(tool) = entry.tool.as_ref() else {
        return &icons::BRAIN;
    };
    if tool.status == ToolStatus::Failed {
        return &icons::TRIANGLE_ALERT;
    }
    // Upstream `resolveToolCallIconName`: a plain-text detail's own icon comes first.
    let named = match tool.icon.as_deref() {
        Some("wrench") => Some(&icons::WRENCH),
        Some("square_terminal") => Some(&icons::SQUARE_TERMINAL),
        Some("eye") => Some(&icons::EYE),
        Some("pencil") => Some(&icons::PENCIL),
        Some("search") => Some(&icons::SEARCH),
        Some("bot") => Some(&icons::BOT),
        Some("sparkles") => Some(&icons::SPARKLES),
        Some("brain") => Some(&icons::BRAIN),
        Some("mic_vocal") => Some(&icons::MIC_VOCAL),
        _ => None,
    };
    if let Some(named) = named.filter(|_| tool.kind == ToolKind::PlainText) {
        return named;
    }
    let name = tool.name.trim().to_ascii_lowercase();
    match tool.kind {
        ToolKind::Shell | ToolKind::WorktreeSetup => &icons::SQUARE_TERMINAL,
        ToolKind::Read => &icons::EYE,
        ToolKind::Edit | ToolKind::Write => &icons::PENCIL,
        ToolKind::Search | ToolKind::Fetch => &icons::SEARCH,
        ToolKind::SubAgent => &icons::BOT,
        ToolKind::Plan => &icons::BRAIN,
        _ if name == "thinking" => &icons::BRAIN,
        _ if name == "speak" => &icons::MIC_VOCAL,
        _ => &icons::WRENCH,
    }
}

/// What a work row says: its label and the secondary label after it.
fn work_labels(entry: &TimelineEntry) -> (String, Option<String>) {
    match entry.tool.as_ref() {
        Some(tool) => (tool.display_name.clone(), tool.summary.clone()),
        None if entry.kind == TimelineKind::Reasoning => (THINKING.to_owned(), None),
        None => (entry.title.clone(), Some(entry.body.clone())),
    }
}

/// Keep cancellation presentation-only so a late result can still settle the call.
fn displayed_tool_status(child_status: Option<&str>, status: ToolStatus) -> ToolStatus {
    match (child_status, status) {
        (Some("completed" | "failed" | "canceled"), ToolStatus::Running) => ToolStatus::Canceled,
        _ => status,
    }
}

/// The most calls an opened summary builds whether they are in sight or not.
const MOUNTED_CALLS: usize = 40;

/// A run of tool calls and thoughts: one collapsed row, or a summary row over several that
/// expands into them (upstream tool-call grouping, `OverviewToolCallGroupView`). `start`: where
/// the run begins in the timeline's rows. `thinking`: the run ends in the thought the running
/// turn is still writing.
fn work_run(
    state: &State,
    run: &[TimelineEntry],
    start: usize,
    thinking: bool,
    t: &Theme,
    session: SessionPane<'_>,
) -> El {
    let child_status = session.child.map(|c| c.status);
    let [entry] = run else {
        let key = format!("work-{}", run.first().map_or("", |entry| &entry.id));
        let expanded = state.timeline_expanded.contains(&key);
        let summary = timeline::work_summary(state.settings.lang(), run);
        // Upstream `buildOverviewGroup`'s `isLoading`: a call still runs, or a thought is
        // still being written.
        let running = thinking
            || run.iter().any(|entry| {
                entry.tool.as_ref().is_some_and(|tool| {
                    displayed_tool_status(child_status, tool.status) == ToolStatus::Running
                })
            });
        let mut group = col()
            .key(key.clone())
            .role("group")
            .self_stretch()
            .mx(-WORK_ROW_BLEED)
            .child(work_header(
                &key,
                None,
                &icons::WRENCH,
                summary,
                None,
                WorkState {
                    lang: state.settings.lang(),
                    expanded,
                    reasoning: false,
                    failed: false,
                    running,
                    // Upstream passes `borderlessWhenExpanded` for a group's header.
                    borderless: true,
                },
                t,
            ));
        if expanded {
            // Upstream `IndentRail`: the calls inset under the summary behind a 1 pt rule that
            // lines up with the summary's glyph.
            let mut rail = col()
                .self_stretch()
                .ml(1.0)
                .pl(20.0)
                .border_sides([0.0, 0.0, 0.0, 1.0], t.border);
            let last = run.len() - 1;
            let place = move |index| WorkRow {
                thinking: thinking && index == last,
                standalone: false,
            };
            if run.len() > MOUNTED_CALLS {
                rail.push_child(stream::calls(
                    session.key(&format!("{key}-rows")),
                    session.source,
                    run,
                    start,
                    place,
                ));
            } else {
                for (index, entry) in run.iter().enumerate() {
                    rail.push_child(tool_row(state, entry, place(index), t, session));
                }
            }
            group.push_child(
                col()
                    .key(format!("{key}-calls"))
                    .w_full()
                    .max_h(400.0)
                    .scroll(ScrollSpec { stick_bottom: true })
                    .pt(4.0)
                    .px(WORK_ROW_BLEED)
                    .child(rail)
                    .with_scroll_bar(t),
            );
        }
        return group;
    };
    tool_row(
        state,
        entry,
        WorkRow {
            thinking,
            standalone: true,
        },
        t,
        session,
    )
}

#[derive(Clone, Copy)]
struct WorkState {
    lang: Lang,
    expanded: bool,
    reasoning: bool,
    failed: bool,
    running: bool,
    /// The expanded header stands alone as a pill over a borderless detail (upstream
    /// `borderlessWhenExpanded`, a summary's header) rather than topping a card.
    borderless: bool,
}

/// Upstream's chevron is `chevron-right` at 12 scaled by 1.3.
const WORK_CHEVRON: f32 = metrics::ICON_XS * 1.3;

/// Upstream's `LabelShimmer` over the displayed thought label: a stepped white highlight
/// crosses the label in 32 frames. Shape it as one run to retain the base text's kerning.
fn thinking_label(base: El, label: &'static str) -> El {
    let run = rune::text::Run::new(label);
    let mut highlight = row().absolute(0.0, 0.0).a11y_hidden();
    for (index, letter) in run.as_str().char_indices() {
        highlight.push_child(
            text(letter.to_string())
                .font(type_scale::base())
                .color(Color::WHITE)
                .advance_in(&run, index)
                .cycle(Cycle {
                    period: 32.0 / 30.0,
                    phase: index as f32 * 0.075,
                    stops: &[
                        (0.0, 0.0),
                        (0.1, 0.45),
                        (0.16, 1.0),
                        (0.24, 1.0),
                        (0.3, 0.45),
                        (0.4, 0.0),
                    ],
                    still: 0.0,
                    fps: 30.0,
                }),
        );
    }
    el().child(base).child(highlight)
}

/// Upstream `ExpandableBadge`'s pressable header: a 1 pt clear border and 8 pt of padding, a
/// 22 pt icon slot (a chevron under the pointer and while expanded), the label and its
/// secondary label, 14 pt muted (in the foreground colour under the pointer or expanded).
/// Toggling holds the header where it is on screen (upstream `useDisclosureHold`); a lone call's
/// toggle also opens or closes the group it will head (`group`) once a second call follows it.
/// Longest header label kept before the row's own ellipsis cuts it: far wider than any window,
/// so a huge command is not shaped whole.
const ONE_LINE_MAX_CHARS: usize = 1024;

/// `text` on one line, as CSS `white-space: nowrap` shows it: each run of whitespace,
/// newlines included, becomes one space.
fn one_line(text: &str) -> String {
    let mut out = String::new();
    for (index, word) in text.split_whitespace().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= ONE_LINE_MAX_CHARS {
            let mut end = ONE_LINE_MAX_CHARS;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            break;
        }
    }
    out
}

fn work_header(
    key: &str,
    group: Option<String>,
    glyph: &'static Icon,
    label: String,
    secondary: Option<String>,
    work: WorkState,
    t: &Theme,
) -> El {
    let ink = if work.expanded {
        t.foreground
    } else {
        t.foreground_muted
    };
    let glyph_ink = if work.failed {
        t.destructive.alpha(0.8)
    } else {
        ink
    };
    // Upstream `labelLoading`: a running call's label is the foreground colour at 72%.
    let label_ink = if work.running { t.foreground } else { ink };
    // Upstream shows the chevron in place of the glyph while the row is hovered or expanded.
    let (glyph_shown, chevron_shown) = if work.expanded {
        (0.0, 1.0)
    } else {
        (1.0, 0.0)
    };
    let chevron_inset = (22.0 - WORK_CHEVRON) / 2.0;
    // Match the original label before localizing the header and its shimmer.
    let thinking = work.running && label == THINKING;
    let thought_label = if work.reasoning {
        tr(work.lang, "思考")
    } else {
        THINKING
    };
    let label = if work.reasoning {
        thought_label.to_owned()
    } else {
        label
    };
    // Upstream's `numberOfLines={1}` (`white-space: nowrap`) folds a multi-line command into
    // one line; `truncate` alone still breaks at `\n` and grows the header with the command.
    let secondary = secondary.map(|secondary| one_line(&secondary));
    let a11y = match &secondary {
        Some(secondary) => format!("{label} {secondary}"),
        None => label.clone(),
    };
    let toggle = key.to_owned();
    let header_key = format!("{key}-toggle");
    let hold = header_key.clone();
    let label = text(label)
        .font(type_scale::base())
        .color(label_ink)
        .group_color(t.foreground)
        .opacity(if work.running { 0.72 } else { 1.0 });
    let mut header = row()
        .key(header_key)
        .role("button")
        .label(a11y)
        .expanded(work.expanded)
        .busy(work.running)
        .focusable(true)
        .w_full()
        .px(9.0)
        .py(5.0)
        .center_y()
        .radius(8.0)
        .hover_group()
        .on_press_tx(move |state: &mut State, tx: &mut Tx| {
            tx.keep_on_screen(hold.clone());
            if work.reasoning {
                // Remember an explicit collapse independently of the preference. An
                // explicit expansion already uses the ordinary row key.
                let collapsed = format!("collapsed-thought-{toggle}");
                if work.expanded {
                    state.timeline_expanded.remove(&toggle);
                    state.timeline_expanded.insert(collapsed);
                    if let Some(group) = &group {
                        state.timeline_expanded.remove(group);
                    }
                    return;
                }
                state.timeline_expanded.remove(&collapsed);
            }
            match &group {
                Some(group) => toggle_standalone_tool_row(state, &toggle, group),
                None => toggle_timeline_row(state, &toggle),
            }
        })
        .child(
            // Upstream `iconBadge`'s `marginRight: spacing[1]`.
            el().size(22.0, 22.0)
                .mr(4.0)
                .center()
                .child(
                    icon(glyph, metrics::ICON_XS)
                        .color(glyph_ink)
                        .group_opacity(glyph_shown, 0.0),
                )
                .child(
                    icon(&icons::CHEVRON_RIGHT, WORK_CHEVRON)
                        .color(t.foreground)
                        .absolute(chevron_inset, chevron_inset)
                        .rotate(if work.expanded {
                            std::f32::consts::FRAC_PI_2
                        } else {
                            0.0
                        })
                        .group_opacity(chevron_shown, 1.0),
                ),
        )
        .child(if thinking {
            thinking_label(label, thought_label)
        } else {
            label
        });
    if let Some(secondary) = secondary {
        header.push_child(
            text(secondary)
                .font(type_scale::base())
                .color(ink)
                .group_color(t.foreground)
                .ml(8.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if work.expanded {
        // Upstream `pressableExpanded`: attached to the detail card under it, its 1 pt border
        // drawn so the two read as one card (`pressableExpandedAttached`), or a lone pill
        // (`pressableExpandedDetached`, a full radius the renderer clamps to half the height).
        header = header.fill(t.surface_hover);
        header = if work.borderless {
            header.radius(999.0)
        } else {
            header.corners([8.0, 8.0, 0.0, 0.0]).border(1.0, t.border)
        };
    }
    header
}

/// Where a tool row sits.
#[derive(Clone, Copy)]
struct WorkRow {
    /// A thought the running turn is still writing.
    thinking: bool,
    /// The row stands alone rather than inside an expanded summary.
    standalone: bool,
}

/// Upstream `ToolCall`'s `maxDetailHeight`: 400 for a lone call, and
/// `GROUPED_TOOL_CALL_DETAIL_MAX_HEIGHT` inside a summary.
fn detail_max_height(standalone: bool) -> f32 {
    if standalone { 400.0 } else { 200.0 }
}

/// One tool call or thought: its header, and while expanded the card under it with what the
/// call did (its command and output, its diff or content, its error).
fn tool_row(
    state: &State,
    entry: &TimelineEntry,
    place: WorkRow,
    t: &Theme,
    session: SessionPane<'_>,
) -> El {
    let child_status = session.child.map(|c| c.status);
    let WorkRow {
        thinking,
        standalone,
    } = place;
    let key = entry.id.clone();
    let reasoning = entry.kind == TimelineKind::Reasoning;
    let expanded = state.timeline_expanded.contains(&key)
        || (reasoning
            && state.settings.auto_expand_reasoning
            && !state
                .timeline_expanded
                .contains(&format!("collapsed-thought-{key}")));
    let (label, secondary) = work_labels(entry);
    let status = entry
        .tool
        .as_ref()
        .map(|tool| displayed_tool_status(child_status, tool.status));
    let body = match status {
        Some(status) => status.display_body(state.settings.lang()),
        None => &entry.body,
    };
    let mut header = work_header(
        &key,
        // A group takes its first call's id (`work-{id}`, as `work_run` keys it).
        standalone.then(|| format!("work-{key}")),
        tool_icon(entry),
        label,
        secondary,
        WorkState {
            lang: state.settings.lang(),
            expanded,
            reasoning,
            failed: status == Some(ToolStatus::Failed),
            running: status == Some(ToolStatus::Running)
                || (thinking && entry.kind == TimelineKind::Reasoning),
            borderless: false,
        },
        t,
    );
    let cwd = (!session.cwd.trim().is_empty()).then(|| std::path::Path::new(session.cwd));
    if let Some(path) = entry.tool.as_ref().and_then(|tool| tool.file_path.clone())
        && (std::path::Path::new(&path).is_absolute()
            || !state
                .history_controls
                .archived_tabs
                .contains_key(session.agent_id)
            || cwd.is_some_and(std::path::Path::is_dir))
    {
        let cwd = cwd.map(std::path::Path::to_owned);
        let home = session.workspace(state).filter(|_| !session.remote);
        let home = home.map(|workspace| workspace.id.clone());
        header.push_child(el().grow(1.0));
        header.push_child(
            el().key(format!("{key}-open-file"))
                .role("button")
                .label(tr(state.settings.lang(), "ファイルを開く"))
                .help(tr(state.settings.lang(), "ファイルを開く"))
                .focusable(true)
                .size(22.0, 22.0)
                .center()
                .radius(5.0)
                .hover_fill(t.interaction_highlight)
                .group_opacity(0.0, 1.0)
                .on_press_tx(move |state: &mut State, _: &mut Tx| {
                    crate::sidebar_actions::enter_file_workspace(state, home.as_deref());
                    crate::sidebar_actions::open_timeline_file_at(
                        state,
                        path.clone(),
                        cwd.as_deref(),
                    );
                })
                .child(icon(&icons::FILE, metrics::ICON_XS).color(t.foreground_muted)),
        );
    }
    let mut row_el = col()
        .key(format!("timeline-entry-{}", entry.id))
        .role("group")
        .label(format!("{}: {}", entry.title, body))
        .self_stretch()
        .mx(-WORK_ROW_BLEED)
        .child(header);
    if expanded {
        row_el.push_child(work_detail(entry, body, detail_max_height(standalone), t));
    }
    row_el
}

/// Upstream `ToolCallDetails`: a shell call's `$ command` and output, an edit's diff, a read or
/// write's content (its path is already in the header), or another call's label and output.
fn work_detail(entry: &TimelineEntry, display_body: &str, max_height: f32, t: &Theme) -> El {
    work_detail_card(entry, display_body, max_height, t).with_scroll_bar(t)
}

fn work_detail_card(entry: &TimelineEntry, display_body: &str, max_height: f32, t: &Theme) -> El {
    let mut card = col()
        .key(format!("{}-detail", entry.id))
        .w_full()
        .max_h(max_height)
        .scroll(ScrollSpec::default())
        .border_sides([0.0, 1.0, 1.0, 1.0], t.border)
        .corners([0.0, 0.0, 8.0, 8.0]);
    if entry.kind == TimelineKind::Reasoning {
        // ScrollablePlainTextSection sits flush inside the attached detail wrapper.
        return card.child(
            col()
                .w_full()
                .fill(t.surface2)
                .radius(4.0)
                .border(1.0, t.border)
                .padding(12.0)
                .child(
                    text(entry.body.trim_end().to_owned())
                        .font(
                            type_scale::base()
                                .lh((22.0 * theme::appearance().ui_base_font_size / 14.0).round()),
                        )
                        .color(t.foreground)
                        .w_full()
                        .wrap()
                        .selectable(true),
                ),
        );
    }
    card = card.padding(12.0).gap(6.0);
    let mono = |value: String, color: Color| {
        text(value)
            .font(type_scale::code())
            .color(color)
            .w_full()
            .wrap()
            .selectable(true)
    };
    let Some(tool) = entry.tool.as_ref() else {
        return card.child(
            text(entry.body.clone())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .w_full()
                .wrap()
                .selectable(true),
        );
    };
    let path_in_header = matches!(tool.kind, ToolKind::Edit | ToolKind::Read | ToolKind::Write);
    if tool.kind == ToolKind::Shell
        && let Some(command) = &tool.summary
    {
        // Upstream `ShellDetailSection`: `$ command`, then the output after a blank line.
        let command = command.trim_end_matches('\n');
        let shell = match tool
            .detail
            .as_deref()
            .map(|output| output.trim_start_matches('\n'))
        {
            Some(output) if !output.is_empty() => format!("$ {command}\n\n{output}"),
            _ => format!("$ {command}"),
        };
        card.push_child(mono(shell, t.foreground));
    } else if let Some(summary) = tool.summary.as_ref().filter(|_| !path_in_header) {
        card.push_child(mono(summary.clone(), t.foreground));
    }
    if let Some(detail) = tool
        .detail
        .as_ref()
        .filter(|_| tool.kind != ToolKind::Shell || tool.summary.is_none())
    {
        if tool.kind == ToolKind::Edit {
            let color = |line: &&str| match line.as_bytes().first() {
                Some(b'+') => t.diff_addition,
                Some(b'-') => t.diff_deletion,
                _ => t.foreground_muted,
            };
            // One element per run of lines in a color: a long diff has thousands of lines.
            let lines: Vec<&str> = detail.lines().collect();
            card.push_child(
                col().w_full().children(
                    lines
                        .chunk_by(|a, b| color(a) == color(b))
                        .map(|run| mono(run.join("\n"), color(&run[0]))),
                ),
            );
        } else {
            card.push_child(mono(detail.clone(), t.foreground_muted));
        }
    }
    let error = tool
        .error
        .as_deref()
        .or((tool.status == ToolStatus::Failed).then_some(display_body));
    if let Some(error) = error {
        card.push_child(mono(error.to_owned(), t.destructive));
        return card;
    }
    let summary_shown = tool.summary.is_some() && !path_in_header;
    if !summary_shown && tool.detail.is_none() {
        // Nothing else to show: the path the header names, or the call's status.
        let fallback = tool.summary.as_deref().unwrap_or(display_body).to_owned();
        card.push_child(mono(fallback, t.foreground_muted));
    }
    card
}

fn todo_row(state: &State, entry: &TimelineEntry, t: &Theme) -> El {
    use paseo_protocol::TodoStatus;
    let expanded = state.timeline_expanded.contains(&entry.id);
    // timeline::fold stores task activity titles in Japanese, independently of the display language.
    let lang = state.settings.lang();
    let activity = |en: &str| {
        if lang == Lang::En {
            en.to_owned()
        } else {
            entry.title.clone()
        }
    };
    let (glyph, title) = match entry.title.as_str() {
        "開始" => (&icons::CIRCLE_DOT, activity("Started")),
        "完了" => (&icons::CHECK, activity("Completed")),
        "追加" => (&icons::PLUS, activity("Added")),
        title => (
            &icons::SQUARE_CHECK_BIG,
            match title.strip_suffix("件のタスクを作成") {
                Some(count) => trf(lang, "{0}件のタスクを作成", &[count]),
                None => title.to_owned(),
            },
        ),
    };
    let header = work_header(
        &entry.id,
        None,
        glyph,
        title,
        (!entry.body.is_empty()).then(|| entry.body.clone()),
        WorkState {
            lang: state.settings.lang(),
            expanded,
            reasoning: false,
            failed: false,
            running: false,
            borderless: true,
        },
        t,
    );
    let mut card = col()
        .key(format!("timeline-entry-{}", entry.id))
        .self_stretch()
        .child(header);
    if expanded {
        let mut details = col().w_full().padding(8.0).gap(4.0);
        if entry.todos.is_empty() {
            details.push_child(
                text(tr(state.settings.lang(), "タスクがまだありません。"))
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            );
        }
        for task in &entry.todos {
            let (status, label) = timeline::task_display(task);
            let (glyph, ink, color) = match status {
                TodoStatus::Completed => (
                    &icons::CIRCLE_CHECK,
                    t.foreground_extra_muted,
                    t.foreground_extra_muted,
                ),
                TodoStatus::InProgress => (&icons::CIRCLE_DOT, t.status_dot_running, t.foreground),
                TodoStatus::Pending => {
                    (&icons::CIRCLE, t.foreground_extra_muted, t.foreground_muted)
                }
            };
            let line = label.replace(['\n', '\r'], " ");
            let mut caption = text(line.clone())
                .font(type_scale::base())
                .color(color)
                .shrink()
                .min_w(0.0)
                .truncate();
            if status == TodoStatus::Completed {
                caption = caption.strike(0, line.len(), None);
            }
            details.push_child(
                row()
                    .w_full()
                    .center_y()
                    .gap(8.0)
                    .label(label.to_owned())
                    .child(icon(glyph, 16.0).color(ink))
                    .child(caption),
            );
        }
        card.push_child(details);
    }
    card
}

pub(crate) struct PluginRow {
    key: crate::state::PluginRowKey,
    input: crate::state::PluginRowInput,
    viewport: rune::Live<[f32; 4]>,
    rect: rune::Live<[f32; 4]>,
}

// Drawn coordinates change even when Rune scrolls without rebuilding the view.
// Keep visited rows mounted until they leave the stream so their height stays stable.
pub(crate) fn sync_plugin_rows(state: &mut State) {
    let Some(commands) = &state.bridge_commands else {
        return;
    };
    let mut rows = crate::state::PluginRows::new();
    for row in state.plugin_rows.borrow().iter() {
        let [_, top, _, height] = row.viewport.get();
        let [_, y, _, h] = row.rect.get();
        if state.requested_rows.contains_key(&row.key)
            || (height > 0.0 && h > 0.0 && y + h > top && y < top + height)
        {
            rows.insert(row.key.clone(), row.input.clone());
        }
    }
    if rows != state.requested_rows
        && commands
            .send(crate::bridge::BridgeCommand::PluginTimelineRows(
                rows.clone(),
            ))
            .is_ok()
    {
        state.requested_rows = rows;
    }
}

/// The height of a row the plugin has not drawn yet.
const PENDING_PLUGIN_ROW: f32 = 24.0;

fn plugin_row(state: &State, session: SessionPane<'_>, entry: &TimelineEntry, t: &Theme) -> El {
    let path = session.key(&format!("timeline-entry-{}", entry.id));
    let Some((plugin, key, input)) = plugin_row_input(state, session, entry) else {
        return inert_plugin_row(state.settings.lang(), path, entry, t);
    };
    // A row whose data changed keeps its last tree until the plugin drew the new one.
    let drawn = plugin.timeline.get(&key).filter(|row| {
        let of = &row.input.item;
        of.kind == input.item.kind && of.version == input.item.version
    });
    let has_renderer = || {
        let mut renderers = plugin.timeline_renderers.iter();
        renderers.any(|own| own.kind == input.item.kind && Some(own.version) == input.version())
    };
    let content = match drawn.map(|row| row.tree.as_ref()) {
        // The rows near the viewport are drawn next.
        None if has_renderer() => col().key(path).w_full().h(PENDING_PLUGIN_ROW),
        Some(Some(tree)) => {
            col()
                .key(path.clone())
                .w_full()
                .child(crate::plugin_view::render_panel_tree(
                    state,
                    tree,
                    &plugin.plugin_id,
                    &crate::plugin_view::PluginPalette::new(t),
                    &format!("{path}-plugin"),
                ))
        }
        _ => inert_plugin_row(state.settings.lang(), path, entry, t),
    };
    match session.source.plugin_rect(&entry.id) {
        Some(rect) => content.drawn_rect_into(&rect),
        None => content,
    }
}

/// The installed plugin that draws `entry` and what its row asks of it.
fn plugin_row_input<'a>(
    state: &'a State,
    session: SessionPane<'_>,
    entry: &TimelineEntry,
) -> Option<(
    &'a crate::state::PluginRuntimeSnapshot,
    crate::state::PluginRowKey,
    crate::state::PluginRowInput,
)> {
    let item = entry.plugin.as_ref()?;
    let server = session
        .server_id
        .or_else(|| crate::state::displayed_host(state))?;
    let id = state.plugin_id_on(server, &item.plugin_id);
    let plugin = state.plugins_on(server).find(|p| p.plugin_id == id)?;
    let key = crate::state::PluginRowKey {
        server: server.into(),
        agent: session.agent_id.into(),
        plugin: item.plugin_id.clone(),
        item: item.id.clone(),
    };
    let input = crate::state::PluginRowInput {
        compact: session.compact,
        item: item.clone(),
        timestamp_ms: entry
            .timestamp
            .as_deref()
            .and_then(crate::sidebar_model::iso_millis)
            .unwrap_or_default(),
        theme: state.plugin_theme.get(),
        host_label: match session.server_id {
            Some(server) => crate::state::host_label_for(state, server),
            None => crate::state::displayed_host_label(state),
        },
    };
    input.version()?;
    Some((plugin, key, input))
}

fn inert_plugin_row(lang: Lang, key: String, entry: &TimelineEntry, t: &Theme) -> El {
    let body = tr(lang, &entry.body);
    col()
        .key(key)
        .role("note")
        .label(format!("{} {}", body, entry.title))
        .w_full()
        .radius(8.0)
        .border(1.0, t.border)
        .padding(10.0)
        .gap(4.0)
        .child(
            text(body.to_owned())
                .font(type_scale::base())
                .color(t.foreground)
                .wrap(),
        )
        .child(
            text(entry.title.clone())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .truncate(),
        )
}

/// Upstream notification and error rows: a tinted, rounded row with the level's icon.
fn notice_row(entry: &TimelineEntry, t: &Theme) -> El {
    let level = entry.notice.unwrap_or(timeline::NoticeLevel::Info);
    let (fill, ink) = theme::notice_colors(t, level);
    let glyph = match level {
        timeline::NoticeLevel::Info => &icons::INFO,
        timeline::NoticeLevel::Warning => &icons::TRIANGLE_ALERT,
        timeline::NoticeLevel::Error => &icons::CIRCLE_X,
    };
    row()
        .key(format!("timeline-entry-{}", entry.id))
        .role(if level == timeline::NoticeLevel::Error {
            "alert"
        } else {
            "note"
        })
        .label(format!("{}: {}", entry.title, entry.body))
        .w_full()
        .radius(6.0)
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .items_start()
        .fill(fill)
        .child(icon(glyph, metrics::ICON_MD).color(ink).mt(2.0))
        .child(
            text(entry.body.clone())
                .font(type_scale::base())
                .color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap()
                .selectable(true),
        )
}

/// A divider row such as upstream's compaction marker: rules either side of a muted label.
fn marker_row(state: &State, entry: &TimelineEntry, t: &Theme) -> El {
    let lang = state.settings.lang();
    let still = |glyph| icon(glyph, metrics::ICON_XS).color(t.foreground_muted);
    let (glyph, body) = match &entry.marker {
        Some(TimelineMarker::Compaction(marker)) => (
            if marker.loading {
                // React Native's small `ActivityIndicator`.
                spinner(
                    format!("timeline-entry-{}-spinner", entry.id),
                    tr(lang, "読み込み中"),
                    20.0,
                    t,
                )
            } else {
                still(&icons::SCISSORS)
            },
            marker.display_label(lang),
        ),
        Some(TimelineMarker::ProviderSwitch(moved)) => {
            return provider_switch_row(state, entry, moved, t);
        }
        None => (still(&icons::INFO), entry.body.clone()),
    };
    let rule = || el().h(1.0).grow(1.0).fill(t.border);
    row()
        .key(format!("timeline-entry-{}", entry.id))
        .role("note")
        .label(format!("{}: {}", entry.title, body))
        .w_full()
        .px(16.0)
        .py(12.0)
        .center_y()
        .gap(8.0)
        .child(rule())
        .child(glyph)
        .child(
            text(body)
                .font(type_scale::meta())
                .color(t.foreground_muted),
        )
        .child(rule())
}

/// A provider switch: its divider opens a card with the models and what was handed over
/// (upstream `ProviderSwitchMarker`).
fn provider_switch_row(
    state: &State,
    entry: &TimelineEntry,
    moved: &timeline::ProviderMove,
    t: &Theme,
) -> El {
    let expanded = state.timeline_expanded.contains(&entry.id);
    let rule = || el().h(1.0).grow(1.0).fill(t.border);
    let toggle = entry.id.clone();
    let hold = format!("{toggle}-toggle");
    let header = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(rule())
        .child(
            row()
                .key(hold.clone())
                .role("button")
                .label(entry.body.clone())
                .expanded(expanded)
                .focusable(true)
                .shrink()
                .min_w(0.0)
                .px(8.0)
                .py(4.0)
                .center_y()
                .gap(6.0)
                .radius(6.0)
                .hover_fill(t.surface_hover)
                .on_press_tx(move |state: &mut State, tx: &mut Tx| {
                    tx.keep_on_screen(hold.clone());
                    toggle_timeline_row(state, &toggle);
                })
                .child(icon(&icons::ARROW_RIGHT_LEFT, metrics::ICON_XS).color(t.foreground_muted))
                .child(
                    text(entry.body.clone())
                        .font(type_scale::meta())
                        .color(t.foreground_muted)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    icon(
                        if expanded {
                            &icons::CHEVRON_DOWN
                        } else {
                            &icons::CHEVRON_RIGHT
                        },
                        metrics::ICON_XS,
                    )
                    .color(t.foreground_muted),
                ),
        )
        .child(rule());
    let mut column = col()
        .key(format!("timeline-entry-{}", entry.id))
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(8.0)
        .items_center()
        .child(header);
    if expanded {
        let mut card = col()
            .key(format!("timeline-entry-{}-details", entry.id))
            .w_full()
            .max_w(480.0)
            .px(12.0)
            .py(8.0)
            .gap(4.0)
            .radius(6.0)
            .border(1.0, t.border);
        for line in provider_switch_details(state, moved) {
            card.push_child(
                text(line)
                    .font(type_scale::meta())
                    .color(t.foreground_muted)
                    .wrap()
                    .selectable(true),
            );
        }
        column.push_child(card);
    }
    column
}

fn provider_switch_details(state: &State, moved: &timeline::ProviderMove) -> Vec<String> {
    let lang = state.settings.lang();
    let endpoint = |(provider, model): &(String, Option<String>)| {
        let catalog = state.compose.catalogue(provider);
        let label = catalog.map_or_else(
            || crate::bridge::provider_label(provider),
            |catalog| crate::composer::provider_label(Some(catalog)),
        );
        match model {
            Some(id) => {
                let model = catalog
                    .and_then(|catalog| catalog.model(id))
                    .map_or(id, |model| &model.label);
                format!("{label} ({model})")
            }
            None => label,
        }
    };
    let context = &moved.context;
    let mut lines = vec![
        format!("{} → {}", endpoint(&moved.from), endpoint(&moved.to)),
        trf(
            lang,
            "{0} 件を引き継ぎました ({1} / {2} 文字)",
            &[
                &context.included_items.to_string(),
                &grouped(context.char_count),
                &grouped(context.budget_chars),
            ],
        ),
    ];
    let reasons = context.omitted_reasons.iter().flatten();
    let reasons: Vec<&str> = reasons
        .map(|reason| match reason.as_str() {
            "tail_window_limit" => tr(lang, "ウィンドウ外の古い履歴"),
            "char_budget" => tr(lang, "文字数上限"),
            other => other,
        })
        .collect();
    if context.truncated && !reasons.is_empty() {
        lines.push(trf(lang, "省略: {0}", &[&reasons.join(", ")]));
    }
    lines
}

/// `1234567` as `1,234,567`.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

const COPY_FEEDBACK_SECONDS: f64 = 1.5;

/// Each message button is independent. Quotes share a slot per Markdown reply, so a
/// successful copy invalidates only that reply's memo.
#[derive(Default)]
pub(crate) struct CopyFeedback {
    slots: std::collections::BTreeMap<u64, (u64, f64)>,
}

impl CopyFeedback {
    fn copied(&self, slot: u64) -> Option<u64> {
        self.slots.get(&slot).map(|&(id, _)| id)
    }

    fn record(&mut self, slot: u64, id: u64, now: f64) -> f64 {
        let deadline = now + COPY_FEEDBACK_SECONDS;
        self.slots.insert(slot, (id, deadline));
        deadline
    }

    /// Rune's wake schedules a poll. Returning true on expiry commits the new view.
    pub(crate) fn expire(&mut self, now: f64) -> bool {
        let before = self.slots.len();
        self.slots.retain(|_, (_, deadline)| now < *deadline);
        before != self.slots.len()
    }
}

fn copy_with_feedback(tx: &mut Tx, slot: u64, id: u64, value: String) {
    tx.copy_then(value, move |state: &mut State, result, tx| {
        if result.is_ok() {
            let due = state.timeline_copy.record(slot, id, tx.clock());
            tx.wake_at(due);
        }
    });
}

fn message_copy_button(
    state: &State,
    key: String,
    label: &'static str,
    value: &str,
    t: &Theme,
) -> El {
    let id = body_digest(&key);
    let done = state.timeline_copy.copied(id).is_some();
    let value = value.to_owned();
    super::icon_button(
        key,
        if done { &icons::CHECK } else { &icons::COPY },
        if done {
            tr(state.settings.lang(), "コピーしました")
        } else {
            label
        },
        24.0,
        metrics::ICON_SM,
        t.foreground_muted,
        t,
    )
    .on_press_tx(move |_: &mut State, tx: &mut Tx| copy_with_feedback(tx, id, id, value.clone()))
}

/// Upstream `AssistantTurnFooter`: each action is independently optional.
fn turn_footer(
    state: &State,
    footer: &TurnFooter,
    t: &Theme,
    layer: &mut Vec<El>,
    session: SessionPane<'_>,
) -> El {
    let lang = state.settings.lang();
    let mut content = row()
        .key(footer.key.clone())
        .role("group")
        .label("Turn footer")
        .h(24.0_f32.max(type_scale::meta().line_height))
        .gap(8.0)
        .center_y();
    if let Some(copy) = &footer.copy_text {
        content.push_child(
            message_copy_button(
                state,
                format!("{}-copy", footer.key),
                tr(lang, "ターンをコピー"),
                copy,
                t,
            )
            // Align the glyph with the reply text.
            .ml(-4.0),
        );
    }
    // Fork targets the selected Paseo agent, never its read-only provider timeline.
    if session.interactive
        && session.child.is_none()
        && (footer.boundary_cursor.is_some() || footer.boundary_message_id.is_some())
    {
        content.push_child(turn_actions::fork_menu(
            state,
            &footer.key,
            session,
            t,
            layer,
        ));
    }
    if session.interactive && !footer.metrics.is_empty() {
        content.push_child(turn_actions::stats_button(state, footer, t, layer));
    }
    if let Some(completed) = footer.completed_ms {
        let time = calendar_label(completed, now_millis());
        let timing = |label: String| {
            text(label)
                .font(type_scale::meta())
                .color(t.foreground_muted)
        };
        let key = format!("{}-duration", footer.key);
        content.push_child(if let Some(duration) = &footer.duration {
            // Keep the hit area fixed while the completion timestamp replaces the duration.
            row()
                .hover_group()
                .label(trf(lang, "作業時間 {0}, {1}", &[duration, &time]))
                .child(
                    timing(trf(lang, "作業時間 {0}", &[duration]))
                        .key(key)
                        .group_opacity(1.0, 0.0),
                )
                .child(
                    timing(time)
                        .pin(Some(0.0), Some(0.0), None, None)
                        .group_opacity(0.0, 1.0),
                )
        } else {
            timing(time).key(key)
        });
    }
    col().w_full().pt(4.0).pb(32.0).child(content)
}

/// Upstream `SYNCED_LOADER_OPACITY_STATES`: each of the six steps' opacity of each dot.
const LOADER_STEPS: [[f32; 6]; 6] = [
    [1.0, 0.0, 0.78, 0.0, 0.56, 0.34],
    [0.78, 1.0, 0.56, 0.0, 0.34, 0.0],
    [0.56, 0.78, 0.34, 1.0, 0.0, 0.0],
    [0.34, 0.56, 0.0, 0.78, 0.0, 1.0],
    [0.0, 0.34, 0.0, 0.56, 1.0, 0.78],
    [0.0, 0.0, 1.0, 0.34, 0.78, 0.56],
];

/// Upstream `SYNCED_LOADER_DURATION_MS`, in seconds.
const LOADER_PERIOD: f32 = 0.95;

/// Each dot's loop: it holds each step's opacity for a sixth of the period and then jumps, as
/// upstream's `step-end` keyframes do.
static LOADER_STOPS: LazyLock<[Vec<(f32, f32)>; 6]> = LazyLock::new(|| {
    std::array::from_fn(|dot| {
        let steps = LOADER_STEPS.len();
        let mut stops = Vec::with_capacity(steps * 2 + 1);
        for (step, opacities) in LOADER_STEPS.iter().enumerate() {
            let from = step as f32 / steps as f32;
            let to = (step + 1) as f32 / steps as f32;
            stops.push((from, opacities[dot]));
            stops.push((to - 0.001, opacities[dot]));
        }
        stops.push((1.0, LOADER_STEPS[0][dot]));
        stops
    })
});

/// Upstream `SyncedLoader`: six dots in a 2 × 3 grid filling `size` on its long axis, blinking
/// through their steps together.
fn synced_loader(lang: Lang, size: f32, ink: Color) -> El {
    let gap = (size * 0.12).round().max(1.0);
    let dot = ((size - gap * 2.0) / 3.0).max(2.0);
    let left = (size - (dot * 2.0 + gap)) / 2.0;
    let top = (size - (dot * 3.0 + gap * 2.0)) / 2.0;
    let mut loader = el()
        .role("progressbar")
        .label(tr(lang, "作業中"))
        .size(size, size)
        .pixel_snap(false);
    for index in 0..LOADER_STEPS.len() {
        let stops: &'static [(f32, f32)] = &LOADER_STOPS[index];
        let (column, line) = ((index % 2) as f32, (index / 2) as f32);
        loader.push_child(
            el().key(format!("dot-{index}"))
                .absolute(left + column * (dot + gap), top + line * (dot + gap))
                .size(dot, dot)
                .radius(dot / 2.0)
                .fill(ink)
                .a11y_hidden()
                .cycle(Cycle {
                    period: LOADER_PERIOD,
                    phase: 0.0,
                    stops,
                    still: LOADER_STEPS[0][index],
                    // Six steps a period: sampled well above that, never at the display rate.
                    fps: 30.0,
                }),
        );
    }
    loader
}

/// Upstream's working indicator under a turn still running (`WorkingIndicator` in the footer
/// slot): the 14 pt synced loader and, live and when the prompt's time is known, how long the
/// turn has run, ticking each second.
fn running_indicator(
    state: &State,
    key: &str,
    started_ms: Option<i64>,
    t: &Theme,
    layer: &mut Vec<El>,
    session: SessionPane<'_>,
) -> El {
    let lang = state.settings.lang();
    let label = if state.live_mode {
        tr(lang, "エージェントの出力をリアルタイムで受信中")
    } else {
        tr(lang, "固定のモック応答を受信中")
    };
    let mut content = row()
        .key(session.key(key))
        .role("status")
        .label(label)
        .h(24.0_f32.max(type_scale::meta().line_height))
        .gap(12.0)
        .center_y()
        .child(synced_loader(lang, metrics::ICON_SM, t.foreground).ml(-2.0));
    if session.interactive && session.child.is_none() {
        content.push_child(turn_actions::fork_menu(state, key, session, t, layer));
    }
    // Mock mode draws no elapsed time: its scenes must not depend on the wall clock.
    if let Some(started) = started_ms.filter(|_| state.live_mode) {
        let now = now_millis();
        content.push_child(
            text(timeline::format_duration(now - started))
                .key(session.key(&format!("{key}-elapsed")))
                .font(type_scale::meta().features("'tnum' 1"))
                .color(t.foreground_muted),
        );
    }
    col().w_full().pt(4.0).pb(32.0).child(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn work_header_label_folds_multi_line_command() {
        assert_eq!(
            one_line("python3 - <<'EOF'\n  p = 1\n\tprint(p)\nEOF\n"),
            "python3 - <<'EOF' p = 1 print(p) EOF"
        );
        let long = one_line(&"あ".repeat(ONE_LINE_MAX_CHARS));
        assert!(long.len() <= ONE_LINE_MAX_CHARS && !long.contains('\n'));
    }

    #[test]
    fn a_compaction_in_progress_shows_a_spinner_until_it_is_done() {
        let shown = |loading| {
            let mut state = State::default();
            let agent = state.agent_by_id_mut("agent-claude").unwrap();
            agent.timeline.push(TimelineEntry {
                id: "compacting".into(),
                kind: TimelineKind::System,
                marker: Some(TimelineMarker::Compaction(timeline::Compaction {
                    loading,
                    trigger: None,
                    pre_tokens: None,
                })),
                ..Default::default()
            });
            let mut rt = Runtime::new(state, crate::view, (1440.0, 800.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.settle_all();
            assert!(rt.find("timeline-entry-compacting").is_some());
            rt.find("timeline-entry-compacting-spinner").is_some()
        };
        assert!(shown(true));
        assert!(!shown(false));
    }

    #[test]
    fn split_agent_scroll_and_controls_follow_their_pane() {
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.live_mode = true;
        for id in ["agent-claude", "agent-review"] {
            let agent = state.agent_by_id_mut(id).unwrap();
            agent.timeline = vec![TimelineEntry {
                id: format!("{id}-prompt"),
                kind: TimelineKind::Assistant,
                body: "Line\n".repeat(120),
                ..Default::default()
            }];
            state.timeline_pages.entry(id.to_owned()).or_default();
        }
        state.timeline_pages.get_mut("agent-review").unwrap().load = TimelineLoad::Failed;
        let mut rt = Runtime::new(state, crate::view, (1440.0, 800.0), Env::new(true, 1.0));
        let left = "pane-0-timeline-scroll";
        let right = "pane-1-timeline-scroll";
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.timeline_scroll_key(), right);
        assert!(rt.find("pane-0-agent-timeline-sync-retry").is_some());
        assert!(rt.find("pane-1-agent-timeline-sync-retry").is_none());
        assert!(rt.find("pane-0-composer").is_some());
        assert!(rt.find("pane-1-composer").is_some());
        // Both panes draw their own composer editor.
        assert!(rt.find("pane-0-composer-box").is_some());
        assert!(rt.find("pane-1-composer-box").is_some());

        rt.update(|_, tx| tx.scroll_to_instant(left, 0.0, 0.0));
        rt.frame(0.0);
        rt.update(|state, _| {
            assert!(state.poll_timeline_viewport());
            assert!(state.timeline_pages["agent-review"].away);
            assert!(!state.timeline_pages["agent-claude"].away);
        });
        rt.frame(0.0);
        assert!(rt.find("pane-0-scroll-to-bottom-button").is_some());
        assert!(rt.find("pane-1-scroll-to-bottom-button").is_none());
        rt.update(|state, _| assert!(state.focus_adjacent_pane(Left)));
        rt.frame(0.0);
        assert_eq!(rt.state.timeline_scroll_key(), left);
        assert!(rt.find("pane-0-agent-timeline-sync-retry").is_some());
        assert_eq!(rt.scroll_at_bottom(left), Some(false));
        assert_eq!(rt.scroll_at_bottom(right), Some(true));
    }

    #[test]
    fn split_panes_show_each_own_draft_and_focusing_swaps_composers() {
        use crate::state::PaneDirection::{Left, Right};
        use rune::{Key, KeyEvent};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&right_owner, "right draft".to_owned());
        state.set_composer_text(&left_owner, "left draft".to_owned());
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        let input_in = |rt: &Runtime<State>, pane: &str| {
            rt.elements().into_iter().find(|element| {
                element.key.as_deref() == Some("input")
                    && element.role == "textbox"
                    && element.path.split('/').any(|segment| segment == pane)
            })
        };
        let draft_text =
            |rt: &Runtime<State>, pane: &str| input_in(rt, pane).and_then(|element| element.text);
        assert_eq!(rt.state.composer.text, "right draft");
        assert!(rt.find("pane-0-composer").is_some());
        assert!(rt.find("pane-1-composer").is_some());
        assert!(rt.find("pane-0-composer-draft").is_none());
        assert!(rt.find("pane-1-composer-draft").is_none());
        assert_eq!(draft_text(&rt, "pane-0").as_deref(), Some("left draft"));
        assert_eq!(draft_text(&rt, "pane-1").as_deref(), Some("right draft"));
        assert!(rt.find("pane-0-composer-box").is_some());
        assert!(rt.find("pane-1-composer-box").is_some());

        rt.click("pane-0-composer-box");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert_eq!(rt.state.composer.text, "left draft");
        let composer_path = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("pane-0-composer"))
            .expect("left composer")
            .path;
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.focused && element.path.starts_with(&composer_path)),
            "real editor should take keyboard focus"
        );
        assert_eq!(draft_text(&rt, "pane-1").as_deref(), Some("right draft"));

        rt.key(KeyEvent::from(Key::Text("!".into())));
        rt.frame(0.0);
        assert_eq!(rt.state.composer.text, "left draft!");

        rt.click("pane-1-composer-box");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert_eq!(rt.state.composer.text, "right draft");
        assert_eq!(draft_text(&rt, "pane-0").as_deref(), Some("left draft!"));
    }

    #[test]
    fn unfocused_fullscreen_pane_keeps_its_fullscreen_editor() {
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&left_owner, "left draft".to_owned());
        state.set_composer_text(&right_owner, "right draft".to_owned());
        // Pane A (left) goes fullscreen, then pane B (right) takes focus.
        assert!(state.focus_pane(0));
        state.compose.fullscreen = true;
        assert!(state.focus_pane(1));
        assert!(!state.compose.fullscreen);
        assert!(state.compose.fullscreen_owners.contains(&left_owner));
        assert_eq!(state.composer.text, "right draft");

        let input_text = |rt: &Runtime<State>, pane: &str| {
            rt.elements()
                .into_iter()
                .find(|element| {
                    element.key.as_deref() == Some("input")
                        && element.role == "textbox"
                        && element.path.split('/').any(|segment| segment == pane)
                })
                .and_then(|element| element.text)
        };
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        // Pane A shows its fullscreen TextArea with its own draft; pane B owns the live editor.
        assert!(rt.find("pane-0-composer-collapse").is_some());
        assert!(rt.find("pane-0-composer-toolbar").is_none());
        assert_eq!(input_text(&rt, "pane-0").as_deref(), Some("left draft"));
        assert_eq!(input_text(&rt, "pane-1").as_deref(), Some("right draft"));
        assert!(rt.find("pane-1-composer").is_some());
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert_eq!(rt.state.composer.text, "right draft");

        // Exiting fullscreen from the unfocused pane drops its state without focusing it.
        rt.click("pane-0-composer-collapse");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert!(!rt.state.compose.fullscreen);
        assert!(!rt.state.compose.fullscreen_owners.contains(&left_owner));
        assert!(rt.find("pane-0-composer-toolbar").is_some());

        // Pressing pane A's fullscreen body focuses it and restores fullscreen.
        rt.update(|state, _| {
            assert!(state.focus_pane(0));
            state.compose.fullscreen = true;
            assert!(state.focus_pane(1));
        });
        rt.frame(0.0);
        rt.settle_all();
        rt.click("pane-0-composer-text");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert!(rt.state.compose.fullscreen);
        assert_eq!(rt.state.composer.text, "left draft");
        assert!(rt.find("pane-0-composer-collapse").is_some());
    }

    #[test]
    fn unfocused_fullscreen_draft_tab_keeps_its_fullscreen_editor() {
        use crate::state::PaneDirection::Right;

        let mut state = State::default();
        assert!(state.split_pane(Right));
        let draft_owner = state.selected_composer_key().unwrap();
        assert!(draft_owner.is_draft());
        state.set_composer_text(&draft_owner, "new agent draft".to_owned());
        state.compose.fullscreen = true;
        // Pane B (right) is the new-tab draft; pane A (left) takes focus while B stays fullscreen.
        assert!(state.focus_pane(0));
        assert!(!state.compose.fullscreen);
        assert!(state.compose.fullscreen_owners.contains(&draft_owner));

        let input_text = |rt: &Runtime<State>, pane: &str| {
            rt.elements()
                .into_iter()
                .find(|element| {
                    element.key.as_deref() == Some("input")
                        && element.role == "textbox"
                        && element.path.split('/').any(|segment| segment == pane)
                })
                .and_then(|element| element.text)
        };
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        // The unfocused new-tab pane shows its fullscreen TextArea and collapse toggle.
        assert!(rt.find("pane-1-composer-collapse").is_some());
        assert!(rt.find("pane-1-composer-toolbar").is_none());
        assert!(rt.find("pane-1-draft").is_none());
        assert_eq!(
            input_text(&rt, "pane-1").as_deref(),
            Some("new agent draft")
        );
        assert!(rt.find("pane-0-composer").is_some());

        // Pressing the draft's fullscreen body focuses the pane and restores the live editor.
        rt.click("pane-1-composer-text");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_composer_key(), Some(draft_owner));
        assert!(rt.state.compose.fullscreen);
        assert_eq!(rt.state.composer.text, "new agent draft");
        assert!(rt.find("pane-1-composer-collapse").is_some());
    }

    #[test]
    fn footer_action_in_unfocused_pane_targets_its_agent() {
        use crate::bridge::BridgeCommand;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        for (agent_id, reply_id, message_id) in [
            ("agent-review", "review-reply", "review-message"),
            ("agent-claude", "claude-reply", "claude-message"),
        ] {
            let agent = state.agent_by_id_mut(agent_id).unwrap();
            agent.timeline = vec![
                TimelineEntry {
                    id: format!("{agent_id}-prompt"),
                    kind: TimelineKind::User,
                    body: "Question".into(),
                    message_id: Some(format!("{agent_id}-prompt-message")),
                    ..Default::default()
                },
                TimelineEntry {
                    id: reply_id.into(),
                    kind: TimelineKind::Assistant,
                    body: "Answer".into(),
                    message_id: Some(message_id.into()),
                    ..Default::default()
                },
            ];
        }
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        let footer = "pane-0-turn-footer-review-reply";
        rt.click(&format!("{footer}-fork"));
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        rt.click(&format!("{footer}-fork-new-tab"));
        rt.settle_all();
        let BridgeCommand::ForkContext {
            agent_id,
            boundary_message_id,
            ..
        } = received.try_recv().expect("fork command")
        else {
            panic!("expected a fork command");
        };
        assert_eq!(agent_id, "agent-review");
        assert_eq!(boundary_message_id.as_deref(), Some("review-message"));
    }

    #[test]
    fn permission_prompt_in_unfocused_pane_answers_its_agent() {
        use crate::state::PaneDirection::{Left, Right};
        use crate::state::{MockOutgoingAction, sample_permission};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let mut request = sample_permission(&state);
        request.agent_id = "agent-review".to_owned();
        request.id = "perm-review".to_owned();
        state.pending_permission = Some(request);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert!(
            rt.find("permission-card-12:agent-review-perm-review")
                .is_some()
        );
        rt.click("permission-approve-12:agent-review-perm-review");
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert_eq!(
            rt.state.outgoing_actions,
            [MockOutgoingAction::PermissionResponded {
                permission_id: "perm-review".to_owned(),
                approved: true,
            }]
        );
    }

    #[test]
    fn keyboard_actions_in_unfocused_pane_target_its_agent() {
        use crate::bridge::BridgeCommand;
        use crate::state::PaneDirection::{Left, Right};
        use crate::state::{TimelineLoad, sample_permission};
        use rune::{Key, KeyEvent};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.live_mode = true;
        state
            .timeline_pages
            .entry("agent-review".to_owned())
            .or_default()
            .load = TimelineLoad::Failed;
        let mut permission = sample_permission(&state);
        permission.agent_id = "agent-review".to_owned();
        permission.id = "perm-review".to_owned();
        let agent = state.agent_by_id_mut("agent-review").unwrap();
        agent.pending_permissions.push(permission);
        agent.timeline = vec![
            TimelineEntry {
                id: "review-prompt".into(),
                kind: TimelineKind::User,
                body: "Question".into(),
                message_id: Some("review-prompt-message".into()),
                ..Default::default()
            },
            TimelineEntry {
                id: "review-reply".into(),
                kind: TimelineKind::Assistant,
                body: "Answer".into(),
                message_id: Some("review-message".into()),
                ..Default::default()
            },
        ];
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-claude");
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.focus(key, true));
            rt.frame(0.0);
            rt.key(KeyEvent::from(Key::Text(" ".into())));
            rt.frame(0.0);
        };

        press(&mut rt, "pane-0-agent-timeline-sync-retry");
        assert_eq!(rt.state.selected_agent, "agent-claude");
        press(&mut rt, "permission-approve-12:agent-review-perm-review");
        assert_eq!(rt.state.selected_agent, "agent-claude");
        let footer = "pane-0-turn-footer-review-reply";
        press(&mut rt, &format!("{footer}-fork"));
        assert_eq!(rt.state.selected_agent, "agent-claude");
        press(&mut rt, &format!("{footer}-fork-new-tab"));
        assert_eq!(rt.state.selected_agent, "agent-claude");

        let commands: Vec<_> = received.try_iter().collect();
        assert!(commands.contains(&BridgeCommand::RetryTimeline {
            agent_id: "agent-review".to_owned(),
        }));
        assert!(commands.iter().any(|command| matches!(
            command,
            BridgeCommand::RespondPermission {
                agent_id,
                permission_id,
                ..
            } if agent_id == "agent-review" && permission_id == "perm-review"
        )));
        assert!(commands.iter().any(|command| matches!(
            command,
            BridgeCommand::ForkContext {
                agent_id,
                boundary_message_id,
                ..
            } if agent_id == "agent-review"
                && boundary_message_id.as_deref() == Some("review-message")
        )));
    }

    #[test]
    fn fork_menus_in_split_panes_with_pending_indicators_stay_separate() {
        use crate::bridge::BridgeCommand;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        for id in ["agent-review", "agent-claude"] {
            let agent = state.agent_by_id_mut(id).unwrap();
            agent.timeline.clear();
            agent.turn_open = true;
        }
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        let left = "pane-0-stream-indicator-pending-fork";
        let right = "pane-1-stream-indicator-pending-fork";
        assert!(rt.find(left).is_some());
        assert!(rt.find(right).is_some());
        rt.click(left);
        rt.settle_all();
        rt.frame(0.0);
        assert!(
            rt.find("pane-0-stream-indicator-pending-fork-new-tab")
                .is_some()
        );
        assert!(
            rt.find("pane-1-stream-indicator-pending-fork-new-tab")
                .is_none()
        );
        rt.click("pane-0-stream-indicator-pending-fork-new-tab");
        rt.settle_all();
        let BridgeCommand::ForkContext {
            agent_id,
            boundary_cursor,
            boundary_message_id,
            ..
        } = received.try_recv().expect("fork command")
        else {
            panic!("expected a fork command");
        };
        assert_eq!(agent_id, "agent-review");
        assert!(boundary_cursor.is_none());
        assert!(boundary_message_id.is_none());
    }

    #[test]
    fn rewind_menu_in_unfocused_pane_targets_its_agent() {
        use crate::bridge::BridgeCommand;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.supports_rewind = true;
        for (agent_id, entry_id, message_id, reply_id) in [
            (
                "agent-review",
                "review-prompt",
                "review-message",
                "review-reply",
            ),
            (
                "agent-claude",
                "claude-prompt",
                "claude-message",
                "claude-reply",
            ),
        ] {
            let agent = state.agent_by_id_mut(agent_id).unwrap();
            agent.supports_rewind_conversation = true;
            agent.supports_rewind_files = true;
            agent.supports_rewind_both = true;
            agent.timeline = vec![
                TimelineEntry {
                    id: entry_id.into(),
                    kind: TimelineKind::User,
                    body: "Rewind me".into(),
                    message_id: Some(message_id.into()),
                    ..Default::default()
                },
                TimelineEntry {
                    id: reply_id.into(),
                    kind: TimelineKind::Assistant,
                    body: "Answer".into(),
                    ..Default::default()
                },
            ];
        }
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        let menu = "pane-0-timeline-entry-review-prompt-rewind";
        rt.click(menu);
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert!(rt.find(&format!("{menu}-both")).is_some());
        rt.click(&format!("{menu}-both"));
        rt.settle_all();
        let BridgeCommand::Rewind {
            agent_id,
            message_id,
            ..
        } = received.try_recv().expect("rewind command")
        else {
            panic!("expected a rewind command");
        };
        assert_eq!(agent_id, "agent-review");
        assert_eq!(message_id, "review-message");
    }

    #[test]
    fn peer_sender_opens_known_agent_only() {
        let mut state = State::default();
        let messages = ["agent-review", "unknown"].map(|id| TimelineEntry {
            id: id.into(),
            kind: TimelineKind::User,
            body: "Hello".into(),
            sender: Some(serde_json::from_value(serde_json::json!({"id": id})).unwrap()),
            ..Default::default()
        });
        let keys = messages
            .each_ref()
            .map(|entry| format!("{}-sender", prompt_preview::content_key(entry)));
        state.agent_by_id_mut("agent-claude").unwrap().timeline = messages.into();
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find(&keys[1]).is_none());
        assert!(rt.find("timeline-entry-unknown").is_some());
        assert!(rt.find(&keys[0]).is_some());
        rt.click(&keys[0]);
        assert_eq!(rt.state.selected_agent, "agent-review");
    }

    #[test]
    fn peer_sender_prefers_same_host_live_title_then_supplied_title_then_id() {
        let mut state = State::default();
        state.server_info.get_or_insert_default().server_id = "here".into();
        let mut entry = TimelineEntry::default();
        assert!(peer_sender(&state, &entry, None).is_none());
        entry.sender = Some(
            serde_json::from_value(serde_json::json!({
                "id": "agent-review", "title": "Original"
            }))
            .unwrap(),
        );
        state.agent_by_id_mut("agent-review").unwrap().title = "Renamed".into();
        assert_eq!(
            peer_sender(&state, &entry, None)
                .map(|peer| peer.label)
                .as_deref(),
            Some("Renamed から送信")
        );
        entry.sender.as_mut().unwrap().server_id = Some("here".into());
        assert_eq!(
            peer_sender(&state, &entry, None)
                .map(|peer| peer.label)
                .as_deref(),
            Some("Renamed から送信")
        );
        state
            .agent_by_id_mut("agent-review")
            .unwrap()
            .title_is_placeholder = true;
        assert_eq!(
            peer_sender(&state, &entry, None)
                .map(|peer| peer.label)
                .as_deref(),
            Some("Original から送信")
        );
        state
            .agent_by_id_mut("agent-review")
            .unwrap()
            .title_is_placeholder = false;
        entry.sender.as_mut().unwrap().server_id = Some("elsewhere".into());
        assert_eq!(
            peer_sender(&state, &entry, None)
                .map(|peer| peer.label)
                .as_deref(),
            Some("Original から送信")
        );
        entry.sender.as_mut().unwrap().title = None;
        assert_eq!(
            peer_sender(&state, &entry, None)
                .map(|peer| peer.label)
                .as_deref(),
            Some("agent-review から送信")
        );
    }

    #[test]
    fn peer_sender_defaults_missing_server_id_to_the_displayed_host() {
        let mut state = State::default();
        state.server_info.get_or_insert_default().server_id = "here".into();
        state.agent_by_id_mut("agent-review").unwrap().title = "Local name".into();
        state.connected_hosts.push(
            serde_json::from_value(serde_json::json!({
                "registrationId":"r", "serverId":"remote", "label":"Build",
                "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
                "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
                "nextRetryAt":null, "error":null
            }))
            .unwrap(),
        );
        let entry = TimelineEntry {
            sender: Some(
                serde_json::from_value(serde_json::json!({
                    "id": "agent-review", "title": "Remote name"
                }))
                .unwrap(),
            ),
            ..TimelineEntry::default()
        };
        // The local timeline still resolves the same-host sender to the local agent.
        let local = peer_sender(&state, &entry, None).unwrap();
        assert_eq!(local.label, "Local name から送信");
        assert!(matches!(
            local.target.as_ref().map(|(t, _)| t),
            Some(PeerTarget::Workspace(_))
        ));
        // A remote timeline defaults the omitted serverId to the host being viewed.
        let remote = peer_sender(&state, &entry, Some("remote")).unwrap();
        assert_eq!(remote.label, "Remote name から送信");
        assert!(matches!(
            remote.target.as_ref().map(|(t, _)| t),
            Some(PeerTarget::Remote(server)) if server == "remote"
        ));
    }

    #[test]
    fn terminal_children_cancel_only_unresolved_tool_rows() {
        use ToolStatus::*;
        for child in ["completed", "failed", "canceled"] {
            assert_eq!(displayed_tool_status(Some(child), Running), Canceled);
            for settled in [Completed, Failed, Canceled] {
                assert_eq!(displayed_tool_status(Some(child), settled), settled);
            }
        }
        assert_eq!(displayed_tool_status(Some("running"), Running), Running);
        assert_eq!(displayed_tool_status(None, Running), Running);
    }

    #[test]
    fn streaming_thought_stays_collapsed_with_an_active_header() {
        let mut state = State::default();
        let agent = state.agent_mut("ws-paseo", "agent-claude").expect("agent");
        agent.turn_open = true;
        agent.timeline = vec![TimelineEntry {
            id: "streaming-thought".to_owned(),
            kind: TimelineKind::Reasoning,
            body: "A thought".to_owned(),
            streaming: true,
            ..TimelineEntry::default()
        }];
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let header = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("streaming-thought-toggle"))
            .expect("thought");
        assert_eq!(header.label.as_deref(), Some("思考"));
        assert_eq!(header.expanded, Some(false));
        assert!(header.busy);
        assert!(rt.find("streaming-thought-detail").is_none());
    }

    #[test]
    fn auto_expand_reasoning_respects_manual_toggles() {
        let mut state = State::default();
        state.settings.auto_expand_reasoning = true;
        let agent = state.agent_mut("ws-paseo", "agent-claude").expect("agent");
        agent.timeline = vec![TimelineEntry {
            id: "thought".to_owned(),
            kind: TimelineKind::Reasoning,
            body: "A thought".to_owned(),
            ..TimelineEntry::default()
        }];
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("thought-detail").is_some());
        rt.click("thought-toggle");
        rt.settle_all();
        assert!(rt.find("thought-detail").is_none());
        rt.click("thought-toggle");
        rt.update(|state, tx| {
            state.settings.auto_expand_reasoning = false;
            tx.instant();
        });
        rt.settle_all();
        assert!(rt.find("thought-detail").is_some());
    }

    #[test]
    fn grouped_and_standalone_thoughts_have_independent_expansion_and_scroll_limits() {
        let mut state = State::default();
        crate::scenes::timeline_thinking_scene(&mut state);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("entry-1-thought-detail").is_none());
        assert!(rt.find("thought-check-detail").is_some());
        assert_eq!(
            rt.elements()
                .iter()
                .filter(|el| el.role == "button" && el.label.as_deref() == Some("思考"))
                .count(),
            2
        );
        rt.click("entry-1-thought-toggle");
        rt.update(|state, tx| {
            let agent = state.agent_mut("ws-paseo", "agent-claude").expect("agent");
            for row in &mut agent.timeline {
                if row.kind == TimelineKind::Reasoning {
                    row.body = "Reasoning\n".repeat(40);
                }
            }
            tx.instant();
        });
        rt.settle_all();
        rt.frame(0.0);
        for (key, height) in [
            ("entry-1-thought-detail", 200.0),
            ("thought-check-detail", 400.0),
        ] {
            let (bounds, _) = rt.presented(key).expect(key);
            assert!((bounds[3] - height).abs() < 1.0, "{key}: {bounds:?}");
        }
    }

    #[test]
    fn a_long_diff_shows_its_last_line_in_a_few_elements() {
        let mut state = tool_file_state(false, "/live-agent");
        let agent = state.agent_mut("ws-paseo", "agent-claude").unwrap();
        let mut diff: String = (0..4_000)
            .map(|line| format!("+    let value_{line} = compute({line});\n"))
            .collect();
        diff.push_str(" the end");
        agent.timeline[0].tool.as_mut().unwrap().detail = crate::timeline::bounded_detail(&diff);
        state.timeline_expanded.insert("entry-1-edit-a".into());
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|el| el.text).collect();
        assert!(texts.iter().any(|text| text.ends_with("the end")));
        let lines = texts.iter().filter(|text| text.contains("value_"));
        assert_eq!(lines.count(), 1);
    }

    #[test]
    fn tool_file_link_opens_without_toggling() {
        let state = tool_file_state(false, "/live-agent");
        assert_tool_file_click(state, "/live-agent/src/query/bookmarks.rs");
    }

    #[test]
    fn archived_tool_file_uses_original_cwd() {
        let cwd = std::env::temp_dir();
        let state = tool_file_state(true, cwd.to_str().unwrap());
        assert_tool_file_click(state, cwd.join("src/query/bookmarks.rs").to_str().unwrap());
    }

    #[test]
    fn missing_archived_cwd_hides_only_relative_file_links() {
        let state = tool_file_state(true, "/missing-archived-agent-404");
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("entry-1-edit-a-toggle").is_some());
        assert!(rt.find("entry-1-edit-a-open-file").is_none());

        let mut state = tool_file_state(true, "/missing-archived-agent-404");
        let tab = state.history_controls.archived_tabs.get_mut("old").unwrap();
        tab.session.timeline[0].tool.as_mut().unwrap().file_path = Some("/absolute.rs".into());
        assert_tool_file_click(state, "/absolute.rs");
    }

    fn tool_file_state(archived: bool, cwd: &str) -> State {
        let mut state = State::default();
        assert_ne!(state.selected_workspace().unwrap().path, cwd);
        let agent = state.agent_mut("ws-paseo", "agent-claude").unwrap();
        agent.timeline.retain(|row| row.id == "entry-1-edit-a");
        if archived {
            let timeline = agent.timeline.clone();
            let row = crate::state::HistoryEntry {
                agent_id: "old".into(),
                workspace_id: Some("gone".into()),
                cwd: cwd.into(),
                archived: true,
                title: "Old".into(),
                provider: agent.provider.clone(),
                archive: None,
                has_workspace_placement: false,
                status_label: String::new(),
                updated: String::new(),
            };
            crate::internal_link::open_archived(&mut state, &row);
            let tab = state.history_controls.archived_tabs.get_mut("old").unwrap();
            tab.session.timeline = timeline;
            tab.error = None;
        } else {
            agent.config.cwd = cwd.into();
        }
        state
    }

    fn assert_tool_file_click(state: State, expected: &str) {
        use crate::state::MockOutgoingAction;
        let expanded = state.timeline_expanded.clone();
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let ([x, y, _, h], _) = rt.presented("entry-1-edit-a-toggle").expect("tool header");
        rt.pointer_move(x + 12.0, y + h / 2.0);
        rt.frame(0.0);
        rt.click("entry-1-edit-a-open-file");
        assert_eq!(rt.state.timeline_expanded, expanded);
        assert_eq!(
            rt.state.outgoing_actions,
            [MockOutgoingAction::OpenFileRequested {
                editor_id: Some("vscode".to_owned()),
                path: expected.to_owned(),
            }]
        );
    }

    #[test]
    fn remote_plugin_timeline_rows_render_inert_placeholder() {
        let mut state = State::default();
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "host".into(),
            ..Default::default()
        });
        state.plugin_runtime_snapshots = vec![crate::state::PluginRuntimeSnapshot {
            plugin_id: "local-example".into(),
            ..Default::default()
        }];
        let entry = TimelineEntry {
            id: "p1".into(),
            ..Default::default()
        }
        .with_plugin(crate::timeline::PluginItem {
            id: "item-1".into(),
            plugin_id: "local-example".into(),
            kind: "build".into(),
            version: 1.into(),
            data: serde_json::Value::Null,
        });
        state.remote_agent = Some(crate::state::RemoteAgentView {
            server_id: "remote".into(),
            agent_id: "agent-remote".into(),
            workspace_id: None,
            host_label: "Build".into(),
            request_id: 1,
            loading: false,
            pending_before: None,
            error: None,
            session: AgentSession {
                id: "agent-remote".into(),
                title: "Remote".into(),
                timeline: vec![entry],
                ..Default::default()
            },
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            retention: Default::default(),
            epoch: None,
            retirements: Default::default(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: Default::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
            sending: false,
            send_request_id: 0,
            send_error: None,
        });
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        // No local plugin runtime row is mounted or requested for the remote item.
        assert!(rt.state.plugin_rows.borrow().is_empty());
        let elements = rt.elements();
        let keys: Vec<String> = elements
            .iter()
            .filter_map(|element| element.key.clone())
            .collect();
        assert!(!keys.iter().any(|key| key.contains("-plugin-")), "{keys:?}");
        let placeholder = elements
            .iter()
            .find(|element| element.key.as_deref() == Some("remote-agent-timeline-entry-p1"))
            .expect("inert placeholder row");
        assert_eq!(placeholder.role, "note");
        let label = placeholder.label.clone().unwrap_or_default();
        assert!(label.contains("local-example · build/1"), "{label:?}");
    }
}
