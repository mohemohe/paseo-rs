//! Prompt and footer actions and provider-reported turn metrics.

use paseo_protocol::{AgentMetric, AgentMetricTone};
use rune::{Align, El, Icon, Tx, col, el, icon, row, text};
use rune_kit::{HoverCard, Menu, MenuItem, Placement};

use super::{TurnFooter, synced_loader};
use crate::i18n::tr;
use crate::icons;
use crate::state::turn_overlay::{StatsSource, TurnOverlay};
use crate::state::{ForkTarget, State, fork_turn_for};
use crate::theme::{self, Theme, metrics, type_scale};

const FORK: &str = "メッセージをフォーク";
const STATS: &str = "ターンの統計";
const BUTTON: f32 = metrics::ICON_SM + 8.0;

fn trigger(key: String, label: &str, glyph: &'static Icon, open: bool, t: &Theme) -> El {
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

pub(super) fn fork_menu(
    state: &State,
    key: &str,
    session: super::SessionPane<'_>,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let fork = tr(lang, FORK);
    let agent_id = session.agent_id;
    // Two panes can share a turn key (e.g. `stream-indicator-pending` with no rows yet).
    // Scope the overlay and element keys by pane, but keep `key` for the fork lookup.
    let menu_key = session.key(key);
    let open = matches!(&state.turn_overlay, TurnOverlay::Fork(active) if active == &menu_key);
    let pending = state.pending_fork.as_ref().map(|fork| fork.target);
    let mut button = trigger(format!("{menu_key}-fork"), fork, &icons::SPLIT, open, t);
    if pending.is_some() {
        button = button.disabled(true).opacity(0.5);
    } else {
        let menu_key = menu_key.clone();
        button = button.on_press(move |state: &mut State| {
            state.turn_overlay = if open {
                TurnOverlay::Closed
            } else {
                TurnOverlay::Fork(menu_key.clone())
            };
        });
        if !open {
            button = button.help(fork).help_above().help_delay(0.25);
        }
    }
    let owner = menu_key.clone();
    let mut menu = Menu::new(format!("{menu_key}-fork-menu"))
        .label(fork)
        .trigger(button)
        .open(open)
        .min_width(220.0)
        .placement(Placement::BottomStart)
        .on_close(move |state: &mut State| {
            if state.pending_fork.is_none()
                && matches!(&state.turn_overlay, TurnOverlay::Fork(active) if active == &owner)
            {
                state.turn_overlay.dismiss();
            }
        });
    if open {
        for (target, suffix, label) in [
            (ForkTarget::Tab, "new-tab", tr(lang, "新しいタブにフォーク")),
            (
                ForkTarget::Workspace,
                "new-workspace",
                tr(lang, "新しいワークスペースにフォーク"),
            ),
        ] {
            let footer = key.to_owned();
            let agent_id = agent_id.to_owned();
            let leading = if pending == Some(target) {
                synced_loader(lang, metrics::ICON_SM, t.foreground)
            } else {
                icon(&icons::SPLIT, metrics::ICON_SM).color(t.foreground)
            };
            menu = menu.item(
                MenuItem::new(label)
                    .key(format!("{menu_key}-fork-{suffix}"))
                    .lead(leading)
                    .disabled(pending.is_some() && pending != Some(target))
                    .on_select(move |state: &mut State| {
                        if state.pending_fork.is_none() {
                            fork_turn_for(state, &agent_id, &footer, target);
                        }
                    }),
            );
        }
    }
    menu.build(&theme::kit(t.dark), layer)
}

pub(super) fn rewind_menu(
    state: &State,
    entry: &crate::state::TimelineEntry,
    t: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    use paseo_protocol::AgentRewindMode;
    let lang = state.settings.lang();
    let rewind = tr(lang, "このメッセージに巻き戻す");

    let modes = state.rewind_modes(entry);
    if modes.is_empty() {
        return None;
    }
    let key = format!("timeline-entry-{}-rewind", entry.id);
    let open = matches!(&state.turn_overlay, TurnOverlay::Rewind(active) if active == &entry.id);
    let pending = state
        .pending_rewinds
        .get(&state.selected_agent)
        .map(|request| request.mode);
    let mut button = trigger(key.clone(), rewind, &icons::ROTATE_CCW_CLOCK, open, t);
    if pending.is_some() {
        button = button.disabled(true).opacity(0.5);
    } else {
        let id = entry.id.clone();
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
    let mut menu = Menu::new(format!("{key}-menu"))
        .label(rewind)
        .trigger(button)
        .open(open)
        .min_width(248.0)
        .placement(Placement::BottomEnd)
        .on_close(|state: &mut State| {
            if !state.pending_rewinds.contains_key(&state.selected_agent) {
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
            let id = entry.id.clone();
            let mut item = MenuItem::new(label)
                .key(format!("{key}-{suffix}"))
                .disabled(pending.is_some())
                .on_select(move |state: &mut State| state.rewind_prompt(&id, mode));
            if pending == Some(mode) {
                item = item.lead(synced_loader(lang, metrics::ICON_SM, t.foreground));
            }
            menu = menu.item(item);
        }
    }
    Some(menu.build(&theme::kit(t.dark), layer))
}

pub(super) fn stats_button(
    state: &State,
    footer: &TurnFooter,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let stats = tr(state.settings.lang(), STATS);
    let kit = theme::kit(t.dark);
    let open = state.turn_overlay.shows_stats(&footer.key);
    let changed = |source| {
        let key = footer.key.clone();
        move |state: &mut State, active: bool, tx: &mut Tx| {
            state.turn_overlay.stats_changed(&key, source, active, tx);
        }
    };
    let button = trigger(
        format!("{}-stats", footer.key),
        stats,
        &icons::CHART_NO_AXES_COLUMN,
        open,
        t,
    )
    .on_hover_change(changed(StatsSource::Trigger))
    .on_focus_change(changed(StatsSource::Focus));
    let mut card = HoverCard::new(format!("{}-stats", footer.key))
        .trigger(button)
        .open(open)
        .placement(Placement::TopStart)
        .gutter(8.0)
        .min_width(220.0)
        .surface_fill(kit.c.layer_01)
        .role("dialog")
        .label(stats);
    if open {
        card = card.on_hover_tx(changed(StatsSource::Surface)).child(
            col()
                .key(format!("{}-stats-details", footer.key))
                // HoverCard supplies 4 of the 12 pt inset.
                .padding(8.0)
                .gap(8.0)
                .on_escape(|state: &mut State, _| {
                    state.turn_overlay.dismiss();
                })
                .child(text(stats).font(type_scale::base()).color(t.foreground))
                .child(metric_rows(&footer.metrics, t)),
        );
    }
    // HoverCard defaults to a full-width anchor. Keep this one flush with the glyph's button.
    card.build(&kit, layer).size(BUTTON, BUTTON)
}

/// Upstream `MetricsList`.
pub(in crate::view) fn metric_rows(metrics: &[AgentMetric], t: &Theme) -> El {
    let font = type_scale::sm().lh(type_scale::sm().size * 1.4);
    let mut list = col().gap(6.0);
    for metric in metrics {
        let ink = match metric.tone {
            Some(AgentMetricTone::Ok) => t.status_success,
            Some(AgentMetricTone::Warning) => t.status_warning,
            Some(AgentMetricTone::Danger) => t.status_danger,
            _ => t.foreground,
        };
        list.push_child(
            row()
                .gap(24.0)
                .justify_between()
                .child(
                    text(metric.label.clone())
                        .font(font)
                        .color(t.foreground_muted)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(metric.value.clone())
                        .font(font.features("'tnum' 1"))
                        .color(ink)
                        .align(Align::End)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scenes, view};
    use rune::{Env, Key, KeyEvent, Runtime};

    const STATS_BUTTON: &str = "turn-footer-entry-2-stats";
    const DETAILS: &str = "turn-footer-entry-2-stats-details";

    fn runtime(scene: fn(&mut State)) -> Runtime<State> {
        let mut state = State::default();
        scene(&mut state);
        state.turn_overlay.dismiss();
        let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    #[test]
    fn stats_open_on_hover_or_keyboard_focus_and_close_on_escape() {
        assert!(runtime(scenes::default_scene).find(STATS_BUTTON).is_none());
        let mut rt = runtime(scenes::turn_stats_scene);
        let (x, y) = rt.find(STATS_BUTTON).expect("stats");
        assert!(rt.find(DETAILS).is_none());
        rt.pointer_move(x, y);
        rt.frame(0.0);
        assert!(rt.find(DETAILS).is_some());
        let elements = rt.elements();
        for expected in [STATS, "Model", "claude-opus-5-5", "60%", "$0.050"] {
            assert!(
                elements
                    .iter()
                    .any(|el| el.text.as_deref() == Some(expected)),
                "{expected}"
            );
        }
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(0.0);
        assert!(rt.find(DETAILS).is_none());
        rt.pointer_move(0.0, 0.0);
        rt.update(|_, tx| tx.focus(STATS_BUTTON, true));
        rt.frame(0.0);
        assert!(rt.find(DETAILS).is_some());
        assert!(!rt.state.turn_overlay.expire(1.0));
    }

    #[test]
    fn footer_and_fork_destinations_follow_upstream_order() {
        let mut rt = runtime(scenes::turn_stats_scene);
        let positions = ["copy", "fork", "stats", "duration"].map(|action| {
            rt.find(&format!("turn-footer-entry-2-{action}"))
                .expect(action)
                .0
        });
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        rt.click("turn-footer-entry-2-fork");
        let tab = rt.find("turn-footer-entry-2-fork-new-tab").expect("tab");
        let workspace = rt
            .find("turn-footer-entry-2-fork-new-workspace")
            .expect("workspace");
        assert!(tab.1 < workspace.1);
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(0.0);
        assert!(rt.find("turn-footer-entry-2-fork-new-tab").is_none());
    }
}
