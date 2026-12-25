//! The explorer's pull request tab (upstream `git/pull-request-panel`).
use paseo_protocol::{
    PullRequestTimelineItem as Item, PullRequestTimelineKind as Kind,
    PullRequestTimelineReviewState as ReviewState,
};
use rune::{Color, El, Icon, ScrollSpec, Shape, Tx, col, el, icon, row, spacer, text};
use rune_kit::Markdown;

use super::sidebar::{AVATAR_TEXT, identity_color};
use super::{ScrollBarExt, icon_button};
use crate::State;
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::pull_request::{self as timeline, Entry, Section, Thread};
use crate::sidebar_actions;
use crate::sidebar_model::{CheckKind, PrCheck, PrPipeline, PrReview, PrState, PullRequestHint};
use crate::state::GitAction;
use crate::theme::{Theme, type_scale};

pub(super) fn glyph(pull_request: &PullRequestHint, t: &Theme) -> (&'static Icon, Color) {
    match pull_request.state {
        PrState::Open if pull_request.draft => {
            (icons::named("GitPullRequestDraft"), t.foreground_muted)
        }
        PrState::Open => (&icons::GIT_PULL_REQUEST, t.status_success),
        PrState::Merged => (&icons::GIT_MERGE, t.status_merged),
        PrState::Closed => (&icons::GIT_PULL_REQUEST_CLOSED, t.status_danger),
    }
}

/// The pull request as a tab of its own (upstream `panels/pull-request/content.tsx`).
pub(super) fn tab(state: &State, t: &Theme) -> El {
    if let Some(pull_request) = state.selected_pull_request() {
        return panel(state, pull_request, t);
    }
    let lang = state.settings.lang();
    col()
        .key("pull-request-empty-state")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .center()
        .gap(8.0)
        .padding(24.0)
        .child(
            text(tr(lang, "プルリクエストはまだありません"))
                .font(type_scale::base())
                .color(t.foreground),
        )
        .child(
            muted(
                tr(
                    lang,
                    "このチェックアウトのプルリクエストを作成すると、ここに詳細が表示されます。",
                ),
                t,
            )
            .wrap(),
        )
}

/// The line that folds a section (upstream `SectionHeader`), without its summary.
fn section_header(
    state: &State,
    section: Section,
    title: &'static str,
    detail: &str,
    ring: Option<El>,
    t: &Theme,
) -> El {
    let open = is_open(state, section);
    // The ring takes the chevron's place, which moves to the end of the line.
    let trailing = ring.is_some().then(|| chevron(open, t));
    row()
        .key(format!("pr-pane-section-{section:?}"))
        .role("button")
        .label(if detail.is_empty() {
            title.to_owned()
        } else {
            format!("{title}. {detail}")
        })
        .focusable(true)
        .expanded(open)
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .hover_fill(t.surface_hover)
        .child(ring.unwrap_or_else(|| chevron(open, t)))
        .child(
            col()
                .shrink()
                .child(
                    text(title)
                        .font(type_scale::base())
                        .color(t.foreground)
                        .truncate(),
                )
                .children((!detail.is_empty()).then(|| muted(detail, t).truncate())),
        )
        .child(spacer())
        .children(trailing)
        .on_press(move |s: &mut State| s.toggle_pull_request_section(section))
}

fn is_open(state: &State, section: Section) -> bool {
    state
        .pull_request_pane()
        .is_none_or(|pane| !pane.folded_sections.contains(&section))
}

fn count_pill(key: String, count: usize, glyph: &'static Icon, color: Color, t: &Theme) -> El {
    row()
        .key(key)
        .gap(4.0)
        .center_y()
        .child(icon(glyph, 12.0).color(color))
        .child(muted(&count.to_string(), t))
}

pub(super) fn panel(state: &State, pull_request: &PullRequestHint, t: &Theme) -> El {
    let lang = state.settings.lang();
    let (state_icon, state_color) = glyph(pull_request, t);
    let url = pull_request.url.clone();
    let mut toolbar = row().w_full().h(36.0).px(8.0).gap(4.0).center_y().child(
        row()
            .key("pr-pane-view-pr")
            .role("link")
            .label(tr(lang, "ブラウザで表示"))
            .focusable(true)
            .center_y()
            .gap(6.0)
            .px(6.0)
            .py(4.0)
            .radius(6.0)
            .hover_fill(t.surface_hover)
            .child(icon(&icons::EXTERNAL_LINK, 14.0).color(t.foreground_muted))
            .child(muted(tr(lang, "ブラウザで表示"), t))
            .on_press(move |s: &mut State| sidebar_actions::open_pr_link(s, &url)),
    );
    if state.host_supports("checkoutRefresh") {
        toolbar = toolbar.child(spacer()).child(
            icon_button(
                "pr-pane-refresh",
                &icons::ROTATE_CW,
                tr(lang, "更新"),
                28.0,
                16.0,
                t.foreground_muted,
                t,
            )
            .on_press(|s: &mut State| {
                sidebar_actions::run_git_action(s, GitAction::Refresh);
                s.refresh_pull_request();
            }),
        );
    }
    let mut meta = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(icon(state_icon, 14.0).color(state_color))
        .child(
            text(pull_request.state.label(pull_request.draft, lang))
                .font(type_scale::sm_medium())
                .color(state_color),
        );
    if let Some(number) = pull_request.number {
        let (.., prefix) = timeline::forge_words(&pull_request.url);
        meta.push_child(muted(&format!("{prefix}{number}"), t));
    }
    let details = &pull_request.details;
    if let Some((given, required)) = details.approvals {
        let color = if given >= required {
            t.status_success
        } else {
            t.foreground_muted
        };
        let label = trf(
            lang,
            "{0} / {1} 承認",
            &[&given.to_string(), &required.to_string()],
        );
        meta.push_child(
            row()
                .key("pr-pane-approvals")
                .gap(4.0)
                .center_y()
                .child(icon(&icons::CIRCLE_CHECK, 11.0).color(color))
                .child(muted(&label, t)),
        );
    }
    let mut header = col()
        .w_full()
        .px(12.0)
        .pb(12.0)
        .gap(6.0)
        .child(meta)
        .child(
            text(details.title.clone())
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap()
                .selectable(true),
        )
        .child(muted(&format!("{} ← {}", details.base, details.head), t).w_full());
    let review = details.review.and_then(|review| match review {
        PrReview::Approved => Some(("承認済み", &icons::CIRCLE_CHECK, t.status_success)),
        PrReview::ChangesRequested => Some(("変更をリクエスト", &icons::CIRCLE_X, t.status_danger)),
        PrReview::Pending => None,
    });
    if let Some((label, glyph, color)) = review {
        header.push_child(
            row()
                .key("pr-pane-review")
                .gap(6.0)
                .center_y()
                .child(icon(glyph, 14.0).color(color))
                .child(muted(tr(lang, label), t)),
        );
    }
    col()
        .key("pr-pane-root")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(toolbar)
        .child(
            col()
                .key("pr-pane")
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .scroll(ScrollSpec::default())
                .child(header)
                .child(match &details.pipeline {
                    Some(summary) => pipeline(state, summary, t),
                    None => checks(state, &details.checks, t),
                })
                .children(activity(state, pull_request.number, t))
                .with_scroll_bar(t),
        )
}

/// The ring's segments as start and end lengths along its middle line, clockwise from twelve.
fn ring_segments(counts: &[(CheckKind, usize)], around: f32) -> Vec<(CheckKind, f32, f32)> {
    const GAP: f32 = 2.0;
    // One failure among many checks stays visible.
    const SHORTEST: f32 = 1.5;
    let total: usize = counts.iter().map(|(_, count)| count).sum();
    let mut start = 0.0;
    counts
        .iter()
        .map(|&(kind, count)| {
            let share = around * count as f32 / total as f32;
            let painted = if counts.len() == 1 {
                around
            } else {
                (share - GAP).max(SHORTEST)
            };
            let segment = (kind, start, start + painted);
            start += share;
            segment
        })
        .collect()
}

/// How the checks went as one glyph: each kind's share of the circle, the worst first (upstream
/// `ChecksRing`).
fn checks_ring(counts: &[(CheckKind, usize)], t: &Theme) -> El {
    const SIZE: f32 = 20.0;
    const WIDTH: f32 = 3.0;
    const RADIUS: f32 = (SIZE - WIDTH) / 2.0;
    let around = std::f32::consts::TAU * RADIUS;
    let band = |start: f32, end: f32| {
        let steps = ((end - start) / 0.8).ceil().max(1.0) as usize;
        let edge = move |radius: f32| {
            (0..=steps).map(move |step| {
                let angle = (start + (end - start) * step as f32 / steps as f32) / RADIUS;
                [
                    SIZE / 2.0 + radius * angle.sin(),
                    SIZE / 2.0 - radius * angle.cos(),
                ]
            })
        };
        edge(RADIUS + WIDTH / 2.0)
            .chain(edge(RADIUS - WIDTH / 2.0).rev())
            .collect::<Vec<_>>()
    };
    let circle = |shape: Shape, color| {
        let (first, second) = (band(0.0, around / 2.0), band(around / 2.0, around));
        shape.fill(first, color).fill(second, color)
    };
    let mut shape = circle(Shape::new(), t.surface3);
    for (kind, start, end) in ring_segments(counts, around) {
        let color = match kind {
            CheckKind::Ignored => t.foreground_extra_muted,
            _ => check_look(kind, t).1,
        };
        shape = if counts.len() == 1 {
            circle(shape, color)
        } else {
            shape.fill(band(start, end), color)
        };
    }
    el().key("pr-pane-checks-ring")
        .size(SIZE, SIZE)
        .shape(shape)
}

/// Upstream `ChecksSection`: how the run went, then the checks grouped by what they need.
fn checks(state: &State, checks: &[PrCheck], t: &Theme) -> El {
    let lang = state.settings.lang();
    let folded = state
        .pull_request_pane()
        .map_or(&[][..], |pane| &pane.folded_checks);
    let groups: Vec<_> = CheckKind::ORDER
        .into_iter()
        .map(|kind| (kind, checks.iter().filter(move |check| check.kind == kind)))
        .map(|(kind, group)| (kind, group.collect::<Vec<_>>()))
        .filter(|(_, group)| !group.is_empty())
        .collect();
    let has = |wanted: &[CheckKind]| groups.iter().any(|(kind, _)| wanted.contains(kind));
    let headline = if checks.is_empty() {
        "チェックなし"
    } else if has(&[CheckKind::ActionRequired]) {
        "対応が必要なチェックがあります"
    } else if has(&[CheckKind::Failure, CheckKind::Warning]) {
        "失敗したチェックがあります"
    } else if has(&[CheckKind::Pending]) {
        "完了していないチェックがあります"
    } else {
        "すべてのチェックに合格しました"
    };
    // Folded, only this still says how many failed.
    let detail: Vec<_> = groups
        .iter()
        .map(|(kind, group)| trf(lang, check_look(*kind, t).2, &[&group.len().to_string()]))
        .collect();
    let counts: Vec<_> = groups
        .iter()
        .map(|(kind, group)| (*kind, group.len()))
        .collect();
    let mut section = col()
        .key("pr-pane-checks")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(section_header(
            state,
            Section::Checks,
            tr(lang, headline),
            &detail.join(", "),
            Some(checks_ring(&counts, t)),
            t,
        ));
    if !is_open(state, Section::Checks) {
        return section;
    }
    for (kind, group) in groups {
        let (glyph, color, label) = check_look(kind, t);
        let label = trf(lang, label, &[&group.len().to_string()]);
        let open = !folded.contains(&kind);
        section.push_child(
            row()
                .key(format!("pr-pane-check-group-{kind:?}"))
                .role("button")
                .label(label.clone())
                .focusable(true)
                .expanded(open)
                .w_full()
                .px(12.0)
                .pt(8.0)
                .pb(4.0)
                .gap(4.0)
                .center_y()
                .child(muted(&label, t))
                .child(chevron(open, t))
                .on_press(move |s: &mut State| s.toggle_check_group(kind)),
        );
        if !open {
            continue;
        }
        for (index, check) in group.into_iter().enumerate() {
            section.push_child(check_row(state, kind, index, check, (glyph, color), t));
        }
    }
    section.pb(8.0)
}

/// Upstream `GitLabPipelineSection`.
fn pipeline(state: &State, summary: &PrPipeline, t: &Theme) -> El {
    let lang = state.settings.lang();
    let jobs = state
        .pull_request_pane()
        .and_then(|pane| pane.jobs_of(summary));
    let (stages, message) = match jobs {
        None => (&[][..], None),
        Some(jobs) => match &jobs.result {
            None => (&[][..], Some("パイプラインを読み込み中...")),
            Some(Err(_)) => (&[][..], Some("パイプラインのジョブを読み込めませんでした")),
            Some(Ok(None)) => (&[][..], None),
            Some(Ok(Some(pipeline))) => (
                pipeline.stages.as_slice(),
                pipeline.stages.is_empty().then_some("ジョブなし"),
            ),
        },
    };
    let glyph = |status: &str, allow_failure: bool| {
        let (glyph, color, _) = check_look(CheckKind::of_job(status, allow_failure), t);
        icon(glyph, 14.0).color(color)
    };
    let mut header = section_header(
        state,
        Section::Checks,
        tr(lang, "パイプライン"),
        "",
        None,
        t,
    );
    let mut counted = false;
    for kind in CheckKind::ORDER {
        let count = stages
            .iter()
            .flat_map(|stage| &stage.jobs)
            .filter(|job| CheckKind::of_job(&job.status, job.allow_failure) == kind)
            .count();
        if count == 0 || kind == CheckKind::Ignored {
            continue;
        }
        counted = true;
        let (glyph, color, _) = check_look(kind, t);
        let key = format!("pr-pane-pipeline-{kind:?}");
        header.push_child(count_pill(key, count, glyph, color, t));
    }
    if !counted {
        header.push_child(glyph(&summary.status, false));
    }
    let section = col()
        .key("pr-pane-pipeline")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(header);
    if !is_open(state, Section::Checks) {
        return section;
    }
    let name = format!("Pipeline #{}", summary.id);
    let mut line = row()
        .key("pr-pane-pipeline-link")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .child(glyph(&summary.status, false))
        .child(job_name(&name, t))
        .child(muted(&summary.status, t).shrink().truncate());
    if let Some(url) = summary.url.clone() {
        line = line
            .child(spacer())
            .child(icon(&icons::EXTERNAL_LINK, 12.0).color(t.foreground_muted));
        line = linked(line, name, url, t);
    }
    let mut section = section
        .pb(8.0)
        .child(line)
        .children(message.map(|message| muted(tr(lang, message), t).px(12.0).py(6.0)));
    for stage in stages {
        section.push_child(
            row()
                .w_full()
                .px(12.0)
                .pt(8.0)
                .pb(4.0)
                .gap(8.0)
                .center_y()
                .child(glyph(&stage.status, false))
                .child(muted(&stage.name.to_uppercase(), t).shrink().truncate()),
        );
        for job in &stage.jobs {
            let mut line = row()
                .key(format!("pr-pane-pipeline-job-{}", job.id))
                .w_full()
                .pl(24.0)
                .pr(12.0)
                .py(6.0)
                .gap(8.0)
                .center_y()
                .child(glyph(&job.status, job.allow_failure))
                .child(job_name(&job.name, t));
            if job.allow_failure {
                line.push_child(muted(tr(lang, "失敗を許可"), t));
            }
            if let Some(seconds) = job.duration_seconds.filter(|seconds| *seconds > 0.0) {
                let duration = crate::timeline::format_duration((seconds * 1000.0) as i64);
                line = line.child(spacer()).child(muted(&duration, t));
            }
            section.push_child(match job.url.clone() {
                Some(url) => linked(line, job.name.clone(), url, t),
                None => line,
            });
        }
    }
    section
}

fn job_name(name: &str, t: &Theme) -> El {
    text(name.to_owned())
        .font(type_scale::sm())
        .color(t.foreground)
        .shrink()
        .truncate()
}

fn linked(line: El, label: String, url: String, t: &Theme) -> El {
    line.role("link")
        .label(label)
        .focusable(true)
        .hover_fill(t.surface_hover)
        .on_press(move |s: &mut State| sidebar_actions::open_pr_link(s, &url))
}

fn chevron(open: bool, t: &Theme) -> El {
    let glyph = if open {
        &icons::CHEVRON_DOWN
    } else {
        &icons::CHEVRON_RIGHT
    };
    icon(glyph, 12.0).color(t.foreground_extra_muted)
}

fn check_row(
    state: &State,
    kind: CheckKind,
    index: usize,
    check: &PrCheck,
    (glyph, color): (&'static Icon, Color),
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let mut line = row()
        .key(format!("pr-pane-check-{kind:?}-{index}"))
        .label(check.name.clone())
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .child(icon(glyph, 14.0).color(color))
        .child(
            text(check.name.clone())
                .font(type_scale::sm())
                .color(t.foreground)
                .shrink()
                .truncate(),
        );
    if let Some(workflow) = &check.workflow {
        line.push_child(muted(workflow, t).shrink().truncate());
    }
    line.push_child(spacer());
    if check.failed && state.pull_request_chat().is_some() {
        let adding = state
            .pull_request_pane()
            .is_some_and(|pane| pane.adding(check));
        let label = if adding {
            "追加中..."
        } else {
            "チャットに追加"
        };
        let check = check.clone();
        line.push_child(
            chat_button(
                format!("pr-pane-check-add-{kind:?}-{index}"),
                tr(lang, label),
                t,
            )
            .on_press(move |s: &mut State| s.add_check_to_chat(&check)),
        );
    }
    if let Some(duration) = &check.duration {
        line.push_child(muted(duration, t));
    }
    let Some(url) = check.url.clone() else {
        return line;
    };
    line.role("link")
        .focusable(true)
        .hover_fill(t.surface_hover)
        .on_press(move |s: &mut State| sidebar_actions::open_pr_link(s, &url))
}

fn check_look(kind: CheckKind, t: &Theme) -> (&'static Icon, Color, &'static str) {
    match kind {
        CheckKind::ActionRequired => (&icons::CIRCLE_ALERT, t.status_warning, "要対応 {0} 件"),
        CheckKind::Warning => (&icons::CIRCLE_X, t.status_warning, "警告 {0} 件"),
        CheckKind::Failure => (&icons::CIRCLE_X, t.status_danger, "失敗 {0} 件"),
        CheckKind::Pending => (&icons::CIRCLE_DOT, t.status_warning, "実行中 {0} 件"),
        CheckKind::Manual => (&icons::CIRCLE_ALERT, t.foreground_muted, "手動 {0} 件"),
        CheckKind::Success => (&icons::CIRCLE_CHECK, t.status_success, "成功 {0} 件"),
        CheckKind::Ignored => (
            icons::named("CircleSlash"),
            t.foreground_muted,
            "スキップ {0} 件",
        ),
    }
}

fn chat_button(key: String, label: &'static str, t: &Theme) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .center_y()
        .gap(4.0)
        .px(6.0)
        .py(3.0)
        .radius(6.0)
        .hover_fill(t.surface_hover)
        .child(icon(icons::named("MessageSquarePlus"), 12.0).color(t.foreground_muted))
        .child(muted(label, t))
}

/// Upstream's activity section: reviews and comments, oldest first.
fn activity(state: &State, number: Option<u64>, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    let pane = state.pull_request_pane()?;
    let section = col()
        .key("pr-pane-activity")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border);
    let (message, items) = match &pane.timeline {
        None if pane.loading() => (Some(tr(lang, "読み込み中...")), &[][..]),
        None => return None,
        Some(Err(message)) => (Some(message.as_str()), &[][..]),
        Some(Ok(timeline)) => {
            let error = timeline.error.as_ref().map(|error| {
                if error.message.is_empty() {
                    tr(lang, "プルリクエストのアクティビティを読み込めません")
                } else {
                    error.message.as_str()
                }
            });
            (error, timeline.items.as_slice())
        }
    };
    let entries = timeline::entries(items);
    let attach = state.pull_request_chat().is_some();
    let mut header = section_header(
        state,
        Section::Activity,
        tr(lang, "アクティビティ"),
        "",
        None,
        t,
    );
    let count = |wanted: fn(&Item) -> bool| items.iter().filter(|item| wanted(item)).count();
    let counts = [
        (
            "approved",
            count(|item| reviewed(item, ReviewState::Approved)),
            &icons::CIRCLE_CHECK,
            t.status_success,
        ),
        (
            "changes",
            count(|item| reviewed(item, ReviewState::ChangesRequested)),
            &icons::CIRCLE_X,
            t.status_danger,
        ),
        (
            "comments",
            count(|item| item.kind == Kind::Comment || reviewed(item, ReviewState::Commented)),
            icons::named("MessageSquare"),
            t.foreground_muted,
        ),
    ];
    for (name, count, glyph, color) in counts {
        if count > 0 {
            let key = format!("pr-pane-activity-{name}");
            header.push_child(count_pill(key, count, glyph, color, t));
        }
    }
    let section = section.child(header);
    if !is_open(state, Section::Activity) {
        return Some(section);
    }
    let add_all = (attach && !entries.is_empty()).then(|| {
        row().w_full().justify_end().child(
            chat_button(
                "pr-pane-add-all".into(),
                tr(lang, "すべてチャットに追加"),
                t,
            )
            .on_press(|s: &mut State| s.add_activity_to_chat(None)),
        )
    });
    let message = message.or_else(|| {
        entries
            .is_empty()
            .then(|| tr(lang, "まだアクティビティはありません"))
    });
    let mut body = col()
        .w_full()
        .gap(8.0)
        .px(12.0)
        .pb(12.0)
        .children(add_all)
        .children(message.map(|message| muted(message, t).w_full().wrap()));
    let look = Look {
        state,
        lang,
        now: timeline::now_millis(),
        attach,
        t,
    };
    for entry in &entries {
        let folded = pane.is_folded(number, entry);
        body.push_child(match entry {
            Entry::Single(item) => look.comment(item, folded),
            Entry::Thread(thread) => look.thread(thread, folded),
            Entry::Review(review, threads) => {
                let mut card = look.comment(review, folded);
                if !folded {
                    card = card.children(threads.iter().map(|thread| {
                        let nested = Entry::Thread(thread.clone());
                        look.thread(thread, pane.is_folded(number, &nested))
                    }));
                }
                card
            }
        });
    }
    Some(section.child(body))
}

fn reviewed(item: &Item, state: ReviewState) -> bool {
    item.kind == Kind::Review && timeline::review_state(item) == state
}

/// What every card of the timeline is drawn with.
struct Look<'a> {
    state: &'a State,
    lang: Lang,
    now: i64,
    attach: bool,
    t: &'a Theme,
}

impl Look<'_> {
    fn card(&self, id: &str) -> El {
        col()
            .key(format!("pr-activity-{id}"))
            .w_full()
            .gap(6.0)
            .padding(8.0)
            .radius(8.0)
            .border(1.0, self.t.border)
    }

    fn header(&self, id: &str, folded: bool) -> El {
        let id = id.to_owned();
        row()
            .key(format!("pr-activity-toggle-{id}"))
            .role("button")
            .focusable(true)
            .expanded(!folded)
            .w_full()
            .gap(6.0)
            .center_y()
            .child(chevron(!folded, self.t))
            .on_press(move |s: &mut State| s.fold_activity(id.clone(), !folded))
    }

    fn open_button(&self, id: &str, url: &str) -> Option<El> {
        let url = Some(url.to_owned()).filter(|url| !url.is_empty())?;
        let button = icon_button(
            format!("pr-activity-open-{id}"),
            &icons::EXTERNAL_LINK,
            tr(self.lang, "ブラウザで表示"),
            20.0,
            12.0,
            self.t.foreground_muted,
            self.t,
        );
        Some(button.on_press(move |s: &mut State| sidebar_actions::open_pr_link(s, &url)))
    }

    fn add_button(&self, id: &str) -> El {
        let key = format!("pr-activity-add-{id}");
        let id = id.to_owned();
        row().w_full().justify_end().child(
            chat_button(key, tr(self.lang, "チャットに追加"), self.t)
                .on_press(move |s: &mut State| s.add_activity_to_chat(Some(&id))),
        )
    }

    /// Adds one comment of a thread.
    fn add_icon(&self, id: &str) -> El {
        let key = format!("pr-activity-add-{id}");
        let id = id.to_owned();
        icon_button(
            key,
            icons::named("MessageSquarePlus"),
            tr(self.lang, "チャットに追加"),
            20.0,
            12.0,
            self.t.foreground_muted,
            self.t,
        )
        .on_press(move |s: &mut State| s.add_activity_to_chat(Some(&id)))
    }

    /// Upstream `ActivityAvatar`: the picture over the author's initial.
    fn avatar(&self, item: &Item, size: f32) -> El {
        let name = item.author.to_lowercase();
        let image = item.avatar_url.as_value().and_then(|url| {
            let images = &self.state.compose.frame_images;
            images.resolver(0, None, "", self.state)(url)
        });
        let avatar = el()
            .key(format!("pr-activity-avatar-{}", item.id))
            .size(size, size)
            .center()
            .radius(size / 2.0)
            .clip_rounded(size / 2.0)
            .fill(identity_color(&name));
        match image {
            Some(image) => avatar.pixels_fit(image.pixels(), rune::SurfaceFit::Fill),
            None => avatar.child(
                text(
                    item.author
                        .chars()
                        .take(1)
                        .collect::<String>()
                        .to_uppercase(),
                )
                .font(AVATAR_TEXT)
                .color(Color::WHITE),
            ),
        }
    }

    fn author(&self, item: &Item) -> El {
        text(item.author.clone())
            .font(type_scale::sm_medium())
            .color(self.t.foreground)
            .shrink()
            .truncate()
    }

    fn age(&self, item: &Item) -> El {
        muted(&timeline::age(self.lang, item.created_at, self.now), self.t)
    }

    fn body(&self, item: &Item) -> Option<El> {
        let body = Some(item.body.trim()).filter(|body| !body.is_empty())?;
        let images = self
            .state
            .compose
            .frame_images
            .resolver(0, None, "", self.state);
        let references = sidebar_actions::forge_references(self.state.selected_workspace());
        let markdown = Markdown::new(crate::markdown_html::to_markdown(body).into_owned())
            // Upstream shows a comment with `destinations="https"`.
            .images(move |source| {
                let allowed = source.trim().starts_with("https://");
                allowed.then(|| images(source)).flatten()
            })
            .hard_breaks(true)
            .selectable(true)
            .text_links(references.clone(), move |run: &str| {
                references
                    .as_ref()
                    .map_or_else(Vec::new, |own| own.links(run))
            })
            .on_link_tx(|s: &mut State, url: &str, _: &mut Tx| {
                sidebar_actions::open_pr_link(s, url);
            })
            .render(&crate::theme::markdown_style(
                self.t,
                &crate::theme::kit(self.t.dark),
            ));
        Some(
            col()
                .key(format!("pr-activity-body-{}", item.id))
                .w_full()
                .child(markdown),
        )
    }

    fn comment(&self, item: &Item, folded: bool) -> El {
        let t = self.t;
        let (label, glyph) = match (item.kind, timeline::review_state(item)) {
            (Kind::Comment, _) => ("コメント済み", None),
            (Kind::Review, ReviewState::Approved) => {
                ("承認済み", Some((&icons::CIRCLE_CHECK, t.status_success)))
            }
            (Kind::Review, ReviewState::ChangesRequested) => (
                "変更をリクエスト",
                Some((&icons::CIRCLE_X, t.status_danger)),
            ),
            (Kind::Review, ReviewState::Commented) => ("レビュー済み", None),
        };
        let color = glyph.map_or(t.foreground_muted, |(_, color)| color);
        let label = tr(self.lang, label);
        let header = self
            .header(&item.id, folded)
            .label(format!("{} {label}", item.author))
            .child(self.avatar(item, 20.0))
            .child(self.author(item))
            .children(glyph.map(|(glyph, color)| icon(glyph, 12.0).color(color)))
            .child(muted(label, t).color(color))
            .child(spacer())
            .child(self.age(item))
            .children(self.open_button(&item.id, &item.url));
        let card = self.card(&item.id).child(header);
        if folded {
            return card;
        }
        let location = item.location.as_ref().map(timeline::path_and_lines);
        card.children(location.map(|location| muted(&location, t).w_full().truncate()))
            .children(self.body(item))
            .children((self.attach && timeline::can_add(item)).then(|| self.add_button(&item.id)))
    }

    fn thread(&self, thread: &Thread<'_>, folded: bool) -> El {
        let t = self.t;
        let id = format!("thread:{}", thread.id);
        let title = thread.location.map_or_else(
            || tr(self.lang, "ディスカッションスレッド").to_owned(),
            timeline::path_and_lines,
        );
        let outdated = thread.location.and_then(|location| location.is_outdated) == Some(true);
        let states = [
            (thread.resolved == Some(true)).then_some("解決済み"),
            outdated.then_some("古い"),
        ];
        let header = self
            .header(&id, folded)
            .label(title.clone())
            .child(
                text(title)
                    .font(type_scale::sm())
                    .color(t.foreground)
                    .shrink()
                    .truncate(),
            )
            .child(spacer())
            .children(
                states
                    .into_iter()
                    .flatten()
                    .map(|state| muted(tr(self.lang, state), t)),
            )
            .children(self.open_button(&id, &thread.comments[0].url));
        let card = self.card(&id).child(header);
        if folded {
            return card;
        }
        card.children(thread.comments.iter().map(|comment| {
            col()
                .w_full()
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(self.avatar(comment, 16.0))
                        .child(self.author(comment))
                        .child(self.age(comment))
                        .child(spacer())
                        .children(self.attach.then(|| self.add_icon(&comment.id))),
                )
                .children(self.body(comment))
        }))
        .children(self.attach.then(|| self.add_button(&id)))
    }
}

fn muted(label: &str, t: &Theme) -> El {
    text(label.to_owned())
        .font(type_scale::sm())
        .color(t.foreground_muted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_shares_its_circle_out_by_count() {
        use CheckKind::{Failure, Pending, Success};
        assert_eq!(ring_segments(&[(Success, 3)], 40.0), [(Success, 0.0, 40.0)]);
        assert_eq!(
            ring_segments(&[(Failure, 1), (Pending, 1), (Success, 18)], 40.0),
            [
                (Failure, 0.0, 1.5),
                (Pending, 2.0, 3.5),
                (Success, 4.0, 38.0)
            ]
        );
        assert!(ring_segments(&[], 40.0).is_empty());
    }
}
