//! The context ring and what hovering it opens (upstream `components/context-window-meter.tsx`,
//! `components/context-window-details.tsx`, `usage/agent-usage.tsx` and `usage/card.tsx`): how
//! full the window is, what the provider reports about the session, then the usage of the
//! agent's account.

use rune::{El, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{HoverCard, Placement};

use super::{Keys, RING, RING_WARNING, arc_icon, palette};
use crate::agent_usage::{self, AgentRef, AgentReport, AgentUsageView, Pace, usage_pace};
use crate::bridge_sidebar::usage_report_view;
use crate::composer::{self, ContextUsage, ControlTarget, ControlsView};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::locale_time::format_reset_time;
use crate::preferences::UsageDisplay;
use crate::sidebar_model::{UsageTone, format_pct, iso_millis, usage_reset_label};
use crate::state::State;
use crate::state::turn_overlay::{CONTEXT_DETAILS, StatsSource};
use crate::theme::{self, Theme, metrics, type_scale};
use crate::view::session::metric_rows;
use crate::view::sidebar::{meter, tone_color, usage_pair, usage_source_glyph};
use crate::view::{ScrollBarExt, icon_button};

const TITLE: &str = "コンテキストウィンドウ";
const NO_DATA: &str = "コンテキストデータがありません";
/// Upstream `USAGE_POPOVER_WIDTH`.
const WIDE: f32 = 300.0;
const GUTTER: f32 = 8.0;
const REFRESH_BUTTON: f32 = 22.0;

/// Upstream `ContextWindowMeter`: a 16 pt ring on a `surface3` track, muted below 70%, amber
/// from 70%, destructive above 90%, and only the track without context data. `None` for a draft.
pub(super) fn context_ring(
    state: &State,
    view: &ControlsView,
    t: &Theme,
    keys: &Keys,
    layer: &mut Vec<El>,
) -> Option<El> {
    let (server_id, agent_id) = match &view.target {
        ControlTarget::Agent { agent_id, .. } => (None, agent_id),
        ControlTarget::Remote {
            server_id,
            agent_id,
            ..
        } => (Some(server_id.clone()), agent_id),
        ControlTarget::Switch(key) => (key.server_id.clone(), &key.agent_id),
        ControlTarget::Draft(_) => return None,
    };
    let agent = AgentRef {
        server_id,
        agent_id: agent_id.clone(),
    };
    let lang = state.settings.lang();
    let kit = theme::kit(t.dark);
    let key = keys.get(CONTEXT_DETAILS);
    let mut ring = el()
        .size(16.0, 16.0)
        .child(icon(&RING, 16.0).absolute(0.0, 0.0).color(t.surface3));
    let label = match view.usage {
        Some(usage) => {
            let fraction = usage.fraction();
            let progress = if fraction > 0.9 {
                t.destructive
            } else if fraction >= 0.7 {
                palette(RING_WARNING, t.destructive)
            } else {
                t.foreground_muted
            };
            ring.push_child(
                icon(arc_icon(fraction), 16.0)
                    .absolute(0.0, 0.0)
                    .color(progress),
            );
            trf(lang, "コンテキストウィンドウ{0}%使用", &[&percent(usage)])
        }
        None => tr(
            lang,
            "コンテキストウィンドウ：コンテキストデータがありません",
        )
        .to_owned(),
    };

    let open = state.turn_overlay.shows_stats(&key);
    let scope = view.session.usage_scope_key.clone();
    let changed = |source| {
        let (key, agent, scope) = (key.clone(), agent.clone(), scope.clone());
        move |state: &mut State, active: bool, tx: &mut Tx| {
            let was_open = state.turn_overlay.shows_stats(&key);
            state.turn_overlay.stats_changed(&key, source, active, tx);
            if !was_open && state.turn_overlay.shows_stats(&key) {
                agent_usage::open(state, &agent, scope.as_deref());
            }
        }
    };
    let trigger = el()
        .key(key.clone())
        .role("img")
        .label(label)
        .focusable(true)
        .expanded(open)
        .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON)
        .center()
        .radius(metrics::TOOLBAR_BUTTON / 2.0)
        .child(ring)
        .on_hover_change(changed(StatsSource::Trigger))
        .on_focus_change(changed(StatsSource::Focus));
    let mut card = HoverCard::new(format!("{key}-card"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::Top)
        .gutter(GUTTER)
        .surface_fill(kit.c.layer_01)
        .role("dialog")
        .label(tr(lang, TITLE));
    if open {
        let usage = state.agent_usage.view(&agent);
        // Usage cards and metrics need the wider card; plain details keep a tooltip's shape.
        let wide = !view.session.metrics.is_empty() || usage != AgentUsageView::Nothing;
        // Stay between the toolbar and the top of the window.
        let available = rune::memo::layout_with(&key, |rect| rect[1]).unwrap_or(520.0);
        let content = details(state, view, usage, &agent, &key, t);
        let body = col()
            .key(format!("{key}-details"))
            .max_h((available - 2.0 * GUTTER - 8.0).max(80.0))
            .on_escape(|state: &mut State, _| {
                state.turn_overlay.dismiss();
            })
            .child(
                col()
                    .key(format!("{key}-scroll"))
                    .w_full()
                    .shrink()
                    .min_h(0.0)
                    .scroll(ScrollSpec::default())
                    // HoverCard supplies 4 of upstream's inset on every side.
                    .child(if wide {
                        content.padding(8.0)
                    } else {
                        content.px(4.0)
                    })
                    .with_scroll_bar(t),
            );
        card = if wide {
            card.width(WIDE)
        } else {
            card.min_width(216.0)
        };
        card = card.on_hover_tx(changed(StatsSource::Surface)).child(body);
    }
    // HoverCard defaults to a full-width anchor.
    Some(
        card.build(&kit, layer)
            .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON),
    )
}

fn percent(usage: ContextUsage) -> String {
    ((usage.fraction() * 100.0).round() as u32).to_string()
}

fn small(value: impl Into<String>, ink: rune::Color) -> El {
    text(value.into())
        .font(type_scale::sm().lh(type_scale::sm().size * 1.4))
        .color(ink)
}

/// Upstream `ContextWindowDetails`.
fn details(
    state: &State,
    view: &ControlsView,
    usage: AgentUsageView<'_>,
    agent: &AgentRef,
    key: &str,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let base = |value: String| text(value).font(type_scale::base()).color(t.foreground);
    let mut summary = col().w_full().gap(6.0).child(base(tr(lang, TITLE).into()));
    match view.usage {
        Some(usage) => {
            summary.push_child(base(trf(lang, "{0}%使用", &[&percent(usage)])));
            summary.push_child(small(
                trf(
                    lang,
                    "{0} / {1}トークン",
                    &[
                        &composer::format_tokens(usage.used_tokens),
                        &composer::format_tokens(usage.max_tokens),
                    ],
                ),
                t.foreground_muted,
            ));
        }
        None => {
            summary.push_child(small(tr(lang, NO_DATA), t.foreground_muted));
        }
    }
    let session = &view.session;
    // A cost the provider reports itself replaces the session's.
    let reports_cost = session
        .metrics
        .iter()
        .any(|metric| metric.label.eq_ignore_ascii_case("cost"));
    if let Some(cost) = session
        .cost_micros
        .filter(|_| !reports_cost)
        .and_then(format_session_cost)
    {
        summary.push_child(small(
            trf(lang, "セッションコスト: {0}", &[&cost]),
            t.foreground_muted,
        ));
    }
    let mut body = col().w_full().gap(12.0).child(summary);
    if !session.metrics.is_empty() {
        body.push_child(metric_rows(&session.metrics, t).key(format!("{key}-metrics")));
    }
    if usage == AgentUsageView::Nothing {
        return body;
    }
    body.push_child(el().w_full().h(1.0).fill(t.border));
    match usage {
        AgentUsageView::Nothing => {}
        AgentUsageView::Loading => {
            body.push_child(small(
                tr(lang, "使用状況を読み込み中..."),
                t.foreground_muted,
            ));
        }
        AgentUsageView::Error(reason) => {
            body.push_child(
                small(
                    trf(lang, "使用状況を読み込めません: {0}", &[reason]),
                    t.foreground_muted,
                )
                .w_full()
                .wrap(),
            );
        }
        AgentUsageView::Ready(reports) => {
            let order = &state.settings.usage.card_order;
            let mut reports: Vec<_> = reports.iter().collect();
            reports.sort_by_key(|report| {
                order
                    .iter()
                    .position(|id| *id == report.entry.id)
                    .unwrap_or(usize::MAX)
            });
            let now = now_ms();
            for report in reports {
                body.push_child(usage_card(state, report, agent, key, now, t));
            }
        }
    }
    body
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Upstream `UsageCard` as an agent's details show it: compact, without pins, refreshable.
fn usage_card(
    state: &State,
    report: &AgentReport,
    agent: &AgentRef,
    key: &str,
    now: i64,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let entry = &report.entry;
    let shown = usage_report_view(entry, lang);
    let prefix = format!("{key}-usage-{}", entry.id);

    let glyph = usage_source_glyph(
        state,
        &shown.glyph,
        shown.icon.as_deref(),
        agent
            .server_id
            .as_deref()
            .or_else(|| crate::state::displayed_host(state)),
        metrics::ICON_SM,
        t.foreground_muted,
    );
    let mut header = row().w_full().gap(8.0).center_y().child(glyph).child(
        text(entry.source_label.clone())
            .font(type_scale::base())
            .color(t.foreground)
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    if let Some(plan) = &shown.plan_label {
        header.push_child(
            el().px(6.0).py(1.0).radius(4.0).fill(t.surface3).child(
                text(plan.clone())
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            ),
        );
    }
    header.push_child(el().grow(1.0));
    let failures = report.failures(now, lang);
    if !failures.is_empty() {
        let (label, dot) = if shown.has_error {
            (tr(lang, "エラー"), t.status_danger)
        } else {
            (tr(lang, "利用不可"), t.foreground_muted)
        };
        header.push_child(
            row()
                .gap(6.0)
                .center_y()
                .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
                .child(small(label, t.foreground_muted)),
        );
    }
    let refreshing = state.agent_usage.is_refreshing(agent, &entry.id);
    let mut refresh = icon_button(
        format!("{prefix}-refresh"),
        if refreshing {
            &icons::LOADER_CIRCLE
        } else {
            &icons::ROTATE_CW
        },
        trf(lang, "{0}を更新", &[&entry.source_label]),
        REFRESH_BUTTON,
        metrics::ICON_SM,
        t.foreground_extra_muted,
        t,
    )
    .help(report.freshness(now, lang))
    .help_above();
    if refreshing {
        refresh = refresh.disabled(true);
    } else {
        let (agent, id) = (agent.clone(), entry.id.clone());
        refresh =
            refresh.on_press(move |state: &mut State| agent_usage::refresh(state, &agent, &id));
    }
    header.push_child(refresh);

    let mut card = col().key(prefix.clone()).w_full().gap(12.0).child(header);
    if let Some(notice) = report.notice(now, lang) {
        card.push_child(small(notice, t.foreground_muted).w_full().wrap());
    }
    for failure in failures {
        card.push_child(small(failure, t.status_danger).w_full().wrap());
    }
    let mut bars = col().w_full().gap(10.0);
    let display = state.settings.usage.display_as;
    // The view keeps the wire order of the same windows.
    for (window, wire) in shown.windows.iter().zip(report.windows()) {
        let percent = window.display_percent(display);
        let value = percent.map_or_else(
            || "—".to_owned(),
            |percent| match display {
                UsageDisplay::Used => trf(lang, "{0} 使用済み", &[&format_pct(percent)]),
                UsageDisplay::Remaining => trf(lang, "残り {0}", &[&format_pct(percent)]),
            },
        );
        let (forecast, tone) = forecast(usage_pace(wire, report.forecast_at(), now), now, lang);
        let resets_at = window.resets_at.as_deref();
        let points = [
            reset_countdown(resets_at, report.retained(), now, lang),
            resets_at
                .and_then(iso_millis)
                .and_then(|at| format_reset_time(at, now, lang)),
            forecast,
        ];
        bars.push_child(bar(
            window.display_label(lang),
            value,
            Some(percent.unwrap_or(0.0)),
            tone.unwrap_or_else(|| window.effective_tone()),
            points,
            t,
        ));
    }
    for balance in &shown.balances {
        let resets_at = balance.resets_at.as_deref();
        bars.push_child(bar(
            balance.display_label(lang),
            balance
                .amount(false, lang)
                .unwrap_or_else(|| "—".to_owned()),
            balance.used_pct(),
            balance.tone.unwrap_or_default(),
            [
                reset_countdown(resets_at, report.retained(), now, lang),
                resets_at
                    .and_then(iso_millis)
                    .and_then(|at| format_reset_time(at, now, lang)),
                None,
            ],
            t,
        ));
    }
    if !shown.windows.is_empty() || !shown.balances.is_empty() {
        card.push_child(bars);
    }
    if !shown.details.is_empty() {
        let mut rows = col().w_full().gap(4.0);
        for detail in &shown.details {
            rows.push_child(usage_pair(
                detail.label.clone(),
                detail.value.clone(),
                t.foreground,
                t,
            ));
        }
        card.push_child(rows);
    }
    if let Some(account) = &shown.account_label {
        card.push_child(small(account.clone(), t.foreground_muted).truncate());
    }
    if state.agent_usage.refresh_failed(agent, &entry.id) {
        card.push_child(small(tr(lang, "使用状況を更新できません"), t.status_danger));
    }
    card
}

/// Upstream `formatResetLabel`: a retained window whose reset passed says so.
fn reset_countdown(
    resets_at: Option<&str>,
    retained: bool,
    now: i64,
    lang: Lang,
) -> Option<String> {
    let resets_at = resets_at?;
    if retained && iso_millis(resets_at)? <= now {
        return Some(tr(lang, "リセット時刻を過ぎています").to_owned());
    }
    usage_reset_label(resets_at, now, lang)
}

/// Upstream `formatPace`: a forecast's sentence, and the tone it gives the meter.
fn forecast(pace: Pace, now: i64, lang: Lang) -> (Option<String>, Option<UsageTone>) {
    match pace {
        Pace::Unknown => (None, None),
        Pace::OnTrack => (None, Some(UsageTone::Default)),
        Pace::Tight => (None, Some(UsageTone::Warning)),
        Pace::Reached => (
            Some(tr(lang, "上限に達しました").to_owned()),
            Some(UsageTone::Danger),
        ),
        Pace::RunsOut(at) => {
            let label = match format_reset_time(at, now, lang) {
                Some(time) => trf(lang, "{0}に上限に到達", &[&time]),
                None => tr(lang, "上限に達した可能性があります").to_owned(),
            };
            (Some(label), Some(UsageTone::Danger))
        }
    }
}

fn bar(
    label: String,
    value: String,
    percent: Option<f64>,
    tone: UsageTone,
    points: [Option<String>; 3],
    t: &Theme,
) -> El {
    let mut item = col().w_full().gap(4.0).child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                text(label)
                    .font(type_scale::sm_medium())
                    .color(t.foreground)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            )
            .child(text(value).font(type_scale::sm()).color(t.foreground)),
    );
    if let Some(percent) = percent {
        item.push_child(meter(percent, tone_color(tone, t), t).w_full());
    }
    let points = points.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    if !points.is_empty() {
        item.push_child(small(points, t.foreground_muted).w_full().wrap());
    }
    item
}

/// Upstream `formatSessionCost`: nothing for no cost, four decimals below a cent.
fn format_session_cost(micros: u64) -> Option<String> {
    if micros == 0 {
        return None;
    }
    let dollars = micros as f64 / 1_000_000.0;
    Some(if dollars < 0.01 {
        format!("${dollars:.4}")
    } else {
        format!("${dollars:.2}")
    })
}
