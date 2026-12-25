//! Agent tracks anchored to the existing composer's pill row (upstream `AgentTracks`).

use paseo_protocol::{
    AgentBackgroundWorkItem, ScheduleStatus, ScheduleSummary, TodoItem, TodoStatus,
};
use rune::{Color, El, ScrollSpec, col, el, icon, row, text};
use rune_kit::{Placement, Popover};

use super::plugin_pills::{PANEL_GUTTER, PANEL_MAX_HEIGHT};
use super::workspace::{running_ring, waiting_ring};
use super::{ScrollBarExt, action_button, composer::pill, icon_button};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::schedules::ScheduleKey;
use crate::sidebar_model::{StatusBucket, agent_bucket, iso_millis};
use crate::state::{AgentSession, ShellMenu, State, set_open_menu};
use crate::theme::{self, Theme, type_scale};
use crate::timeline::{format_duration, task_display};
use crate::tracks::{ArchiveFinished, ChildRow};

/// The pane whose composer the pills are above.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PillPane {
    pub id: Option<u64>,
    pub focused: bool,
}

impl PillPane {
    pub(super) fn key(self, name: &str) -> String {
        super::pane_key(self.id, name)
    }

    /// Pills act on the selected agent, so theirs has to be that one first.
    pub(super) fn focus(self, state: &mut State) {
        super::composer::focus_toolbar_pane(state, self.id);
    }
}

pub(super) fn append(
    state: &State,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    background_work(state, pane, t, layer, pills);
    heartbeats(state, pane, t, layer, pills);
    pills.extend(parent_pill(state, pane, t));
    tasks(state, pane, t, layer, pills);
    subagents(state, pane, t, layer, pills);
}

/// The tracks of the open agent of another host.
pub(super) fn append_remote(
    state: &State,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    pills.extend(remote_parent_pill(state, pane, t));
    tasks(state, pane, t, layer, pills);
}

/// One state of a tracker: its mark and the words that go with it.
type Segment = (Option<StatusBucket>, String);

/// Upstream `ComposerTrackMark`: the running ring, the still waiting ring or a 6 pt dot, each as
/// wide as its visible glyph.
fn mark(key: &str, bucket: StatusBucket, t: &Theme) -> El {
    let dot = |ink| el().size(6.0, 6.0).radius(3.0).fill(ink);
    match bucket {
        StatusBucket::Running => running_ring(key, 12.0, t),
        StatusBucket::Waiting => waiting_ring(t),
        StatusBucket::NeedsInput => dot(t.status_dot_warning),
        StatusBucket::Failed => dot(t.status_dot_danger),
        StatusBucket::Attention => dot(t.status_dot_success),
        StatusBucket::Done => dot(t.foreground_extra_muted),
    }
    .key(format!("{key}-mark"))
}

/// Upstream `ComposerTrackPill`: a pill that names its states and opens a panel over itself.
struct TrackPill<'a> {
    pane: PillPane,
    key: String,
    panel: String,
    menu: ShellMenu,
    segments: Vec<Segment>,
    title: &'a str,
}

impl TrackPill<'_> {
    fn build(
        self,
        state: &State,
        t: &Theme,
        layer: &mut Vec<El>,
        rows: impl FnOnce() -> Rows,
    ) -> El {
        let (menu, pane) = (self.menu, self.pane);
        let open = pane.focused && state.open_menu == Some(menu);
        let label = self
            .segments
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let ink = if open {
            t.foreground
        } else {
            t.foreground_muted
        };
        let segments = self
            .segments
            .into_iter()
            .enumerate()
            .map(|(index, (bucket, words))| {
                row()
                    .center_y()
                    .gap(8.0)
                    .children(
                        bucket.map(|bucket| mark(&format!("{}-{index}", self.key), bucket, t)),
                    )
                    .child(text(words).font(type_scale::sm()).color(ink))
            });
        let mut trigger = pill(&self.key, t)
            .role("button")
            .label(label)
            .expanded(open)
            .focusable(true)
            .hover_fill(t.surface2)
            .child(row().center_y().gap(16.0).children(segments))
            .on_press(move |state: &mut State| {
                pane.focus(state);
                set_open_menu(state, (!open).then_some(menu));
                if !open && menu == ShellMenu::BackgroundWork {
                    state.refresh_work();
                }
            });
        if open {
            trigger = trigger.fill(t.surface2);
        }
        let mut panel = Popover::new(self.panel.clone())
            .trigger(trigger)
            .label(self.title.to_owned())
            .open(open)
            .placement(Placement::TopStart)
            .gutter(PANEL_GUTTER)
            .padding(0.0)
            .on_close(|state: &mut State| set_open_menu(state, None));
        if open {
            let rows = rows();
            panel = panel.width(rows.width.clamp(280.0, 620.0)).child(
                col()
                    .key(format!("{}-scroll", self.panel))
                    .max_h(PANEL_MAX_HEIGHT)
                    .py(4.0)
                    .scroll(ScrollSpec::default())
                    .children(rows.list)
                    .with_scroll_bar(t),
            );
        }
        panel.build(&theme::kit(t.dark), layer)
    }
}

/// A panel's rows and the width of the widest: the panel fits its content.
#[derive(Default)]
struct Rows {
    list: Vec<El>,
    width: f32,
}

impl Rows {
    /// Adds a row of `lines` (a base-size title, then small facts) beside `extra` points of
    /// glyphs and actions.
    fn push<'a>(&mut self, element: El, lines: impl IntoIterator<Item = &'a str>, extra: f32) {
        let text = lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let font = if index == 0 {
                    type_scale::base()
                } else {
                    type_scale::sm()
                };
                rune::text::measure(line, &[], font, None).0
            })
            .fold(0.0, f32::max);
        // The rail's margins and padding, and a point so that rounding never truncates.
        self.width = self.width.max(text.ceil() + extra + 24.0 + 1.0);
        self.list.push(element);
    }
}

/// Upstream `ComposerTrackRow`: every panel's rows sit on the same rail.
fn track_row() -> El {
    row()
        .center_y()
        .gap(8.0)
        .min_h(32.0)
        .mx(4.0)
        .px(8.0)
        .py(4.0)
        .radius(6.0)
}

/// A row title over a line of facts.
fn row_text(title: &str, facts: impl IntoIterator<Item = String>, t: &Theme) -> El {
    col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(
            text(title.to_owned())
                .truncate()
                .font(type_scale::base())
                .color(t.foreground),
        )
        .children(facts.into_iter().map(|line| {
            text(line)
                .truncate()
                .font(type_scale::sm().features("'tnum' 1"))
                .color(t.foreground_muted)
        }))
}

fn separator(t: &Theme) -> El {
    el().w_full().h(1.0).my(4.0).fill(t.border)
}

fn row_action(key: String, glyph: &'static rune::Icon, label: String, t: &Theme) -> El {
    icon_button(key, glyph, label, 24.0, 14.0, t.foreground_muted, t)
}

/// A counted label: `one` for one, else `many` with the count.
fn counted(lang: Lang, count: usize, one: &'static str, many: &'static str) -> String {
    if count == 1 {
        tr(lang, one).to_owned()
    } else {
        trf(lang, many, &[&count.to_string()])
    }
}

fn child_segments(lang: Lang, rows: &[ChildRow]) -> Vec<Segment> {
    // Every state present keeps its own mark: a fan-out with one failure still says what works.
    let mut segments: Vec<Segment> = [
        (StatusBucket::Failed, "{0} 件失敗"),
        (StatusBucket::Running, "{0} 件実行中"),
        (StatusBucket::Waiting, "{0} 件待機中"),
    ]
    .into_iter()
    .filter_map(|(bucket, words)| {
        let count = rows.iter().filter(|row| row.bucket() == bucket).count();
        (count > 0).then(|| (Some(bucket), trf(lang, words, &[&count.to_string()])))
    })
    .collect();
    if segments.is_empty() {
        let label = counted(
            lang,
            rows.len(),
            "サブエージェント 1 件",
            "サブエージェント {0} 件",
        );
        segments.push((None, label));
    }
    segments
}

fn subagents(state: &State, pane: PillPane, t: &Theme, layer: &mut Vec<El>, pills: &mut Vec<El>) {
    let lang = state.settings.lang();
    let rows = state.track_rows();
    let archive = state.archive_finished().cloned();
    if rows.is_empty() && archive.is_none() {
        return;
    }
    let segments = child_segments(lang, &rows);
    let track = TrackPill {
        pane,
        key: pane.key("composer-subagents-pill"),
        panel: pane.key("subagents"),
        menu: ShellMenu::Subagents,
        segments,
        title: tr(lang, "サブエージェント"),
    };
    pills.push(track.build(state, t, layer, || {
        let mut list = Rows::default();
        if archive.is_some() || rows.iter().any(|row| row.finished) {
            let label = tr(lang, ARCHIVE_FINISHED);
            let status = if archive.is_some() { 88.0 } else { 0.0 };
            let element =
                archive_finished_row(lang, archive.as_ref(), State::archive_finished_children, t);
            list.push(element, [label], 22.0 + status);
            if !rows.is_empty() {
                list.list.push(separator(t));
            }
        }
        for child in rows {
            let actions = if child.provider { 0.0 } else { 60.0 };
            let (title, facts) = (child.title.clone(), child.subtitle.clone());
            let lines = std::iter::once(title.as_str()).chain(facts.as_deref());
            let open = {
                let child = child.clone();
                move |state: &mut State| state.open_child(&child)
            };
            list.push(child_row(state, child, open, t), lines, 22.0 + actions);
        }
        list
    }));
}

/// The pill over the children of a provider subagent, in that subagent's own pane (upstream
/// `ProviderSubagentChildTrack`).
pub(super) fn nested(
    state: &State,
    (parent, id): (&str, &str),
    pane: Option<u64>,
    t: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let rows: Vec<_> = state.nested_rows(parent, id).collect();
    if rows.is_empty() {
        return None;
    }
    let lang = state.settings.lang();
    let track = TrackPill {
        // The menu names its pane, and the children their parent.
        pane: PillPane {
            id: None,
            focused: true,
        },
        key: super::pane_key(pane, "nested-subagents-pill"),
        panel: super::pane_key(pane, "nested-subagents"),
        menu: ShellMenu::NestedSubagents(pane),
        segments: child_segments(lang, &rows),
        title: tr(lang, "サブエージェント"),
    };
    Some(track.build(state, t, layer, || {
        let mut list = Rows::default();
        if rows.iter().any(|row| row.finished) {
            let (parent, id) = (parent.to_owned(), id.to_owned());
            let archive = move |state: &mut State| state.archive_nested_children(&parent, &id);
            let element = archive_finished_row(lang, None, archive, t);
            list.push(element, [tr(lang, ARCHIVE_FINISHED)], 22.0);
            list.list.push(separator(t));
        }
        for child in rows {
            let (title, facts) = (child.title.clone(), child.subtitle.clone());
            let lines = std::iter::once(title.as_str()).chain(facts.as_deref());
            let (parent, id) = (parent.to_owned(), child.id.clone());
            let open = move |state: &mut State| state.open_nested_child(&parent, &id);
            list.push(child_row(state, child, open, t), lines, 22.0);
        }
        list
    }))
}

const ARCHIVE_FINISHED: &str = "完了したサブエージェントをアーカイブ";

/// Bulk archive, as a row over the list: its progress and failures show on it.
fn archive_finished_row(
    lang: Lang,
    archive: Option<&ArchiveFinished>,
    run: impl Fn(&mut State) + 'static,
    t: &Theme,
) -> El {
    let label = tr(lang, ARCHIVE_FINISHED);
    let running = archive.is_some_and(ArchiveFinished::running);
    let mut line = track_row()
        .key("subagents-archive-finished")
        .role("menuitem")
        .label(label)
        .child(icon(&icons::ARCHIVE, 14.0).color(t.foreground_muted))
        .child(
            text(label)
                .grow(1.0)
                .font(type_scale::base())
                .color(t.foreground),
        );
    if let Some(archive) = archive {
        let status = if running {
            format!("{}/{}", archive.completed(), archive.total)
        } else {
            trf(
                lang,
                "再試行 ({0}/{1})",
                &[&archive.failed.to_string(), &archive.total.to_string()],
            )
        };
        line.push_child(
            text(status)
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    if running {
        return line.disabled(true);
    }
    line.focusable(true).hover_fill(t.surface2).on_press(run)
}

fn child_row(state: &State, child: ChildRow, open: impl Fn(&mut State) + 'static, t: &Theme) -> El {
    let lang = state.settings.lang();
    let id = child.id.clone();
    let kind = if child.provider { "provider" } else { "child" };
    let key = format!("{kind}-row-{id}");
    let bucket = child.bucket();
    let mut glyph =
        el().size(14.0, 14.0)
            .center()
            .child(crate::plugin_icons::agent_provider_glyph(
                &child.icon,
                None,
                14.0,
                t.foreground_muted,
            ));
    if bucket != StatusBucket::Done {
        // Pinned to the glyph's corner, over a knockout of the panel's surface.
        glyph.push_child(
            el().pin(None, None, Some(-5.0), Some(-5.0))
                .size(14.0, 14.0)
                .center()
                .radius(7.0)
                .fill(t.surface1)
                .child(mark(&key, bucket, t)),
        );
    }
    let title = child.title.clone();
    let mut line = track_row()
        .key(key)
        .label(title.clone())
        .help(title.clone())
        .hover_group()
        .child(glyph)
        .child(row_text(&title, child.subtitle.clone(), t));
    let provider = child.provider;
    let error = state.track_error(&id, false).map(str::to_owned);
    if !provider {
        let mut actions = row().center_y().gap(4.0).group_opacity(0.0, 1.0);
        if state.tracks.features.detach {
            let pending = state.track_pending(&id, false);
            let label = tr(
                lang,
                if pending {
                    "切り離し中…"
                } else {
                    "サブエージェントを切り離す"
                },
            );
            let detach = id.clone();
            let button = row_action(
                format!("detach-{id}"),
                icons::named("unlink"),
                label.to_owned(),
                t,
            );
            actions.push_child(if pending {
                button.disabled(true)
            } else {
                button.on_press(move |state: &mut State| state.detach_child(&detach))
            });
        }
        let archive = id.clone();
        actions.push_child(
            row_action(
                format!("archive-{id}"),
                &icons::ARCHIVE,
                tr(lang, "サブエージェントをアーカイブ").to_owned(),
                t,
            )
            .on_press(move |state: &mut State| state.archive_child(&archive)),
        );
        line.push_child(actions);
    }
    if !provider || state.tracks.features.timeline {
        line = line
            .role("button")
            .focusable(true)
            .hover_fill(t.surface2)
            .on_press(open);
    }
    match error {
        Some(error) => col()
            .w_full()
            .child(line)
            .child(row().px(12.0).child(inline_error(&error, t))),
        None => line,
    }
}

fn background_work(
    state: &State,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    let lang = state.settings.lang();
    let count = state.work_count();
    let Some(agent) = state.tracked_agent().filter(|_| count > 0) else {
        return;
    };
    // The same turn state the tab shows, so both marks turn together.
    let bucket = if agent.turn_running() {
        Some(StatusBucket::Running)
    } else {
        (agent.waiting_on > 0).then_some(StatusBucket::Waiting)
    };
    let label = counted(
        lang,
        count,
        "バックグラウンドタスク1件",
        "バックグラウンドタスク{0}件",
    );
    let track = TrackPill {
        pane,
        key: pane.key("composer-background-pill"),
        panel: pane.key("background-work"),
        menu: ShellMenu::BackgroundWork,
        segments: vec![(bucket, label)],
        title: tr(lang, "バックグラウンド作業"),
    };
    pills.push(track.build(state, t, layer, || work_rows(state, t)));
}

/// The agent's heartbeats. Between runs the agent is idle, so the pill has no mark, only when
/// the next run is.
fn heartbeats(state: &State, pane: PillPane, t: &Theme, layer: &mut Vec<El>, pills: &mut Vec<El>) {
    let rows = state.agent_heartbeats();
    if rows.is_empty() {
        return;
    }
    let lang = state.settings.lang();
    let now = now_millis();
    let mut label = counted(lang, rows.len(), "ハートビート 1 件", "ハートビート {0} 件");
    let when = if rows.iter().all(|row| row.status == ScheduleStatus::Paused) {
        Some(tr(lang, "一時停止中").to_owned())
    } else {
        rows.iter().find_map(|row| next_run_label(lang, row, now))
    };
    if let Some(when) = when {
        label = format!("{label} · {when}");
    }
    let track = TrackPill {
        pane,
        key: pane.key("composer-heartbeats-pill"),
        panel: pane.key("heartbeats"),
        menu: ShellMenu::Heartbeats,
        segments: vec![(None, label)],
        title: tr(lang, "ハートビート"),
    };
    pills.push(track.build(state, t, layer, || {
        let manage = tr(lang, "ハートビートを管理");
        let mut list = Rows::default();
        list.push(
            track_row()
                .key("heartbeats-manage")
                .role("menuitem")
                .label(manage)
                .focusable(true)
                .hover_fill(t.surface2)
                .child(text(manage).font(type_scale::base()).color(t.foreground))
                .on_press(State::open_schedules),
            [manage],
            0.0,
        );
        list.list.push(separator(t));
        for row in &rows {
            let title = crate::schedules::row_title_in(lang, row);
            let facts = heartbeat_facts(lang, row, now);
            let element = heartbeat_row(state, row, title, &facts, t);
            list.push(element, [title, facts.as_str()], 60.0);
        }
        list
    }));
}

fn next_run_label(lang: Lang, row: &ScheduleSummary, now: i64) -> Option<String> {
    let at = crate::schedules::next_run(row)?;
    let time = crate::locale_time::format_run_time(at, now, lang);
    Some(trf(lang, "次回 {0}", &[&time]))
}

fn heartbeat_facts(lang: Lang, schedule: &ScheduleSummary, now: i64) -> String {
    let when = if schedule.status == ScheduleStatus::Paused {
        Some(tr(lang, "一時停止中").to_owned())
    } else {
        next_run_label(lang, schedule, now)
    };
    std::iter::once(crate::schedules::cadence_label(&schedule.cadence))
        .chain(when)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn heartbeat_row(
    state: &State,
    schedule: &ScheduleSummary,
    title: &str,
    facts: &str,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let paused = schedule.status == ScheduleStatus::Paused;
    let key = state.heartbeat_key(&schedule.id);
    let action = |name: &str, glyph, words, busy, run: fn(&mut State, &ScheduleKey)| {
        let button = row_action(
            format!("heartbeat-{name}-{}", schedule.id),
            glyph,
            tr(lang, words).to_owned(),
            t,
        );
        let key = key.clone();
        if busy {
            button.disabled(true).opacity(0.5)
        } else {
            button.on_press(move |state: &mut State| run(state, &key))
        }
    };
    let running = state.schedules.running_now.contains(&key);
    let busy = state.schedules.busy.contains(&key);
    track_row()
        .key(format!("heartbeat-row-{}", schedule.id))
        .child(row_text(title, [facts.to_owned()], t))
        .child(action(
            "run",
            &icons::ROTATE_CW,
            "今すぐ実行",
            running,
            State::schedules_run_now,
        ))
        .child(if paused {
            action(
                "resume",
                icons::named("play"),
                "再開",
                busy,
                State::schedules_resume,
            )
        } else {
            action(
                "pause",
                icons::named("pause"),
                "一時停止",
                busy,
                State::schedules_pause,
            )
        })
}

/// The way back from a subagent to the agent that started it, by name.
fn parent_pill(state: &State, pane: PillPane, t: &Theme) -> Option<El> {
    let (_, parent) = state.parent_agent()?;
    let title = (!parent.title_is_placeholder).then_some(&*parent.title);
    let id = parent.id.clone();
    Some(parent_button(
        state,
        pane,
        title,
        agent_bucket(parent),
        move |state| state.open_listed_agent(&id),
        t,
    ))
}

fn remote_parent_pill(state: &State, pane: PillPane, t: &Theme) -> Option<El> {
    let view = state.remote_agent.as_ref()?;
    let id = view.session.parent_agent_id.clone()?;
    let parent = super::session::lookup_peer(state, &view.server_id, &id);
    let title = parent.as_ref().map(|parent| parent.title.trim());
    let title = title.filter(|title| !title.is_empty());
    let server = view.server_id.clone();
    let open = move |state: &mut State| {
        crate::sidebar_actions::open_plugin_agent(state, &server, &id);
    };
    Some(parent_button(
        state,
        pane,
        title,
        StatusBucket::Done,
        open,
        t,
    ))
}

fn parent_button(
    state: &State,
    pane: PillPane,
    title: Option<&str>,
    bucket: StatusBucket,
    open: impl Fn(&mut State) + 'static,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let title = title.unwrap_or(tr(lang, "親に戻る"));
    let key = pane.key("composer-parent-agent-pill");
    let mut element = pill(&key, t)
        .role("button")
        .label(trf(lang, "{0} に戻る", &[title]))
        .focusable(true)
        .hover_fill(t.surface2)
        .hover_group()
        .gap(6.0)
        .pl(8.0)
        .child(
            icon(icons::named("chevron-left"), 14.0)
                .color(t.foreground_muted)
                .group_color(t.foreground),
        );
    if bucket != StatusBucket::Done {
        element.push_child(mark(&key, bucket, t));
    }
    element
        .child(
            text(title.to_owned())
                .max_w(240.0)
                .truncate()
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .group_color(t.foreground),
        )
        .on_press(move |state: &mut State| {
            pane.focus(state);
            open(state);
        })
}

/// Stands in the composer's place on a subagent shown without one: who the parent is, and the
/// way back (upstream `ParentAgentCallout`). `server` is the host of an agent that is not on the
/// displayed one.
pub(crate) fn parent_callout(
    state: &State,
    agent: &AgentSession,
    server: Option<&str>,
    key: String,
    t: &Theme,
) -> Option<El> {
    let lang = state.settings.lang();
    let id = agent.parent_agent_id.clone()?;
    let listed = match server {
        Some(_) => None,
        None => state.agent_by_id(&id),
    };
    let fetched = server.and_then(|server| super::session::lookup_peer(state, server, &id));
    let (title, provider) = match (listed, &fetched) {
        (Some(parent), _) => (
            (!parent.title_is_placeholder).then_some(&*parent.title),
            Some(&*parent.provider),
        ),
        (None, Some(row)) => (Some(&*row.title), Some(&*row.provider)),
        (None, None) => (None, None),
    };
    let mut callout = super::content_width(row())
        .key(key.clone())
        .center_y()
        .gap(12.0)
        .px(12.0)
        .py(12.0)
        .pr(16.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .radius(16.0);
    if let Some(provider) = provider {
        callout.push_child(crate::plugin_icons::agent_provider_glyph(
            provider,
            server.or(crate::state::displayed_host(state)),
            16.0,
            t.foreground,
        ));
    }
    if let Some(bucket) = listed.map(agent_bucket)
        && bucket != StatusBucket::Done
    {
        callout.push_child(mark(&key, bucket, t));
    }
    let title = title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(tr(lang, "親エージェント"));
    let open = tr(lang, "親を開く");
    let title = text(title.to_owned())
        .font(type_scale::base_medium())
        .color(t.foreground)
        .grow(1.0)
        .min_w(0.0)
        .shrink()
        .truncate();
    let server = server.map(str::to_owned);
    let open = action_button(
        format!("{key}-open"),
        open,
        open,
        true,
        t.surface3,
        t.foreground,
        move |state: &mut State, _| {
            let displayed = || crate::state::displayed_host_id(state);
            let host = server.clone().unwrap_or_else(displayed);
            crate::sidebar_actions::open_plugin_agent(state, &host, &id);
        },
    );
    Some(callout.child(title).child(open))
}

fn tasks(state: &State, pane: PillPane, t: &Theme, layer: &mut Vec<El>, pills: &mut Vec<El>) {
    let tasks = state.agent_tasks();
    if tasks.is_empty() {
        return;
    }
    let lang = state.settings.lang();
    let completed = tasks
        .iter()
        .filter(|task| task_display(task).0 == TodoStatus::Completed)
        .count();
    let label = trf(
        lang,
        "{0}/{1}タスク",
        &[&completed.to_string(), &tasks.len().to_string()],
    );
    let track = TrackPill {
        pane,
        key: pane.key("composer-tasks-pill"),
        panel: pane.key("agent-tasks"),
        menu: ShellMenu::Tasks,
        segments: vec![(None, label)],
        title: tr(lang, "タスク"),
    };
    pills.push(track.build(state, t, layer, || {
        let mut list = Rows::default();
        for (index, task) in tasks.iter().enumerate() {
            list.push(task_row(index, task, t), [task_display(task).1], 24.0);
        }
        list
    }));
}

/// Upstream `TaskListRow`.
fn task_row(index: usize, task: &TodoItem, t: &Theme) -> El {
    let (status, words) = task_display(task);
    let (glyph, mark, ink) = match status {
        TodoStatus::Completed => (
            &icons::CIRCLE_CHECK,
            t.foreground_extra_muted,
            t.foreground_extra_muted,
        ),
        TodoStatus::InProgress => (&icons::CIRCLE_DOT, t.status_dot_running, t.foreground),
        TodoStatus::Pending => (&icons::CIRCLE, t.foreground_extra_muted, t.foreground_muted),
    };
    let mut label = text(words.to_owned())
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .truncate()
        .font(type_scale::base())
        .color(ink);
    if status == TodoStatus::Completed {
        label = label.strikes([(0, words.len(), None)]);
    }
    track_row()
        .key(format!("task-row-{index}"))
        .label(words.to_owned())
        .help(words.to_owned())
        .child(icon(glyph, 16.0).color(mark))
        .child(label)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn inline_error(message: &str, t: &Theme) -> El {
    text(message.to_owned())
        .role("alert")
        .label(message.to_owned())
        .w_full()
        .wrap()
        .font(type_scale::SM)
        .color(t.status_danger)
}

fn work_rows(state: &State, t: &Theme) -> Rows {
    let lang = state.settings.lang();
    let mut rows = Rows::default();
    if let Some(error) = state.work_error() {
        rows.push(track_row().child(inline_error(error, t)), [error], 0.0);
        let retry = tr(lang, "再試行");
        rows.push(
            track_row()
                .key("background-work-retry")
                .role("menuitem")
                .label(retry)
                .focusable(true)
                .hover_fill(t.surface2)
                .child(text(retry).font(type_scale::base()).color(t.foreground))
                .on_press(State::refresh_work),
            [retry],
            0.0,
        );
    } else if state.work_items().is_empty() {
        let waiting = tr(lang, "作業の詳細を待っています");
        rows.push(
            track_row().child(
                text(waiting)
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            ),
            [waiting],
            0.0,
        );
    }
    let now = now_millis();
    for item in state.work_items() {
        let (title, facts) = work_text(lang, item, now);
        let lines = std::iter::once(title).chain(facts.iter().map(String::as_str));
        let element = work_row(state, item, title, facts.clone(), t);
        rows.push(element, lines, 88.0);
    }
    rows
}

/// The description names the task; its command then follows, unless it is the name itself.
fn work_text(lang: Lang, item: &AgentBackgroundWorkItem, now: i64) -> (&str, Vec<String>) {
    let kind = tr(
        lang,
        match item.kind.as_str() {
            "shell" => "シェル",
            "monitor" => "監視",
            _ => "その他の作業",
        },
    );
    let command = item.command.as_deref().filter(|s| !s.trim().is_empty());
    let title = item
        .description
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(command)
        .unwrap_or(kind);
    let mut facts: Vec<String> = command
        .filter(|command| *command != title)
        .map(str::to_owned)
        .into_iter()
        .collect();
    facts.push(match iso_millis(&item.started_at) {
        Some(start) => format!("{kind} · {}", format_duration(now.saturating_sub(start))),
        None => kind.to_owned(),
    });
    (title, facts)
}

fn work_row(
    state: &State,
    item: &AgentBackgroundWorkItem,
    title: &str,
    facts: Vec<String>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let mut line = track_row()
        .help(title.to_owned())
        .child(row_text(title, facts, t));
    if state.tracks.features.stop && item.can_stop == Some(true) && item.stop_token.is_some() {
        let pending = state.track_pending(&item.id, true);
        let label = tr(lang, if pending { "停止中…" } else { "停止" });
        let task = item.clone();
        line.push_child(action_button(
            format!("stop-{}", item.id),
            label,
            format!("{label} {title}"),
            !pending,
            Color::TRANSPARENT,
            t.foreground_muted,
            move |state, _| state.stop_work(&task),
        ));
    }
    col()
        .key(format!("work-row-{}", item.id))
        .w_full()
        .child(line)
        .children(
            state
                .track_error(&item.id, true)
                .map(|error| row().px(12.0).child(inline_error(error, t))),
        )
}
