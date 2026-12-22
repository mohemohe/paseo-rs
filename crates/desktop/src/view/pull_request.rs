//! The explorer's pull request tab (upstream `git/pull-request-panel`).
use rune::{Color, El, Icon, ScrollSpec, col, icon, row, spacer, text};

use super::{ScrollBarExt, icon_button};
use crate::State;
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::sidebar_actions;
use crate::sidebar_model::{CheckKind, PrCheck, PrReview, PrState, PullRequestHint};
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
            .on_press(|s: &mut State| sidebar_actions::run_git_action(s, GitAction::Refresh)),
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
        meta.push_child(muted(&format!("#{number}"), t));
    }
    let details = &pull_request.details;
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
                .child(checks(lang, &details.checks, t))
                .with_scroll_bar(t),
        )
}

/// Upstream `ChecksSection`: how the run went, then the checks grouped by what they need.
fn checks(lang: Lang, checks: &[PrCheck], t: &Theme) -> El {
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
    let mut section = col()
        .key("pr-pane-checks")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(
            text(tr(lang, headline))
                .px(12.0)
                .pt(12.0)
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap(),
        );
    for (kind, group) in groups {
        let (glyph, color, label) = check_look(kind, t);
        section.push_child(
            muted(&trf(lang, label, &[&group.len().to_string()]), t)
                .px(12.0)
                .pt(8.0)
                .pb(4.0),
        );
        for (index, check) in group.into_iter().enumerate() {
            section.push_child(check_row(kind, index, check, glyph, color, t));
        }
    }
    section.pb(8.0)
}

fn check_row(
    kind: CheckKind,
    index: usize,
    check: &PrCheck,
    glyph: &'static Icon,
    color: Color,
    t: &Theme,
) -> El {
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
    if let Some(duration) = &check.duration {
        line = line.child(spacer()).child(muted(duration, t));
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

fn muted(label: &str, t: &Theme) -> El {
    text(label.to_owned())
        .font(type_scale::sm())
        .color(t.foreground_muted)
}
