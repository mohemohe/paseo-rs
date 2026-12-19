//! Agent tracks anchored to the existing composer's pill row.

use paseo_protocol::AgentBackgroundWorkItem;
use rune::{El, ScrollSpec, col, icon, row, text};
use rune_kit::{Placement, Popover};

use super::{ScrollBarExt, action_button, composer::pill};
use crate::i18n::{tr, trf};
use crate::icons;
use crate::sidebar_model::iso_millis;
use crate::state::{ShellMenu, State, set_open_menu};
use crate::theme::{self, Theme, type_scale};
use crate::timeline::format_duration;
use crate::tracks::{ChildRow, status_label};

pub(super) fn append(state: &State, t: &Theme, layer: &mut Vec<El>, pills: &mut Vec<El>) {
    let lang = state.settings.lang();
    let rows = state.track_rows();
    if !rows.is_empty() {
        let count = rows.len();
        let label = if count == 1 {
            tr(lang, "サブエージェント 1 件").to_owned()
        } else {
            trf(lang, "サブエージェント {0} 件", &[&count.to_string()])
        };
        let mut trigger = pill("composer-subagents-pill", t)
            .child(text(label.clone()).font(type_scale::SM).color(t.foreground));
        for (status, glyph, ink) in [
            ("running", &icons::LOADER_CIRCLE, t.status_dot_running),
            ("completed", &icons::CIRCLE_CHECK, t.status_success),
            ("failed", &icons::CIRCLE_ALERT, t.status_danger),
            ("canceled", &icons::CIRCLE_X, t.foreground_muted),
        ] {
            let n = rows.iter().filter(|child| child.status == status).count();
            if n > 0 {
                let summary = trf(
                    lang,
                    "{0} 件{1}",
                    &[&n.to_string(), status_label(lang, status)],
                );
                trigger.push_child(
                    row()
                        .center_y()
                        .gap(2.0)
                        .role("status")
                        .label(summary.clone())
                        .help(summary)
                        .child(icon(glyph, 13.0).color(ink))
                        .child(text(n.to_string()).font(type_scale::SM).color(ink)),
                );
            }
        }
        pills.push(popover(
            state,
            t,
            layer,
            ShellMenu::Subagents,
            label,
            trigger,
            || {
                col()
                    .w_full()
                    .gap(4.0)
                    .children(rows.into_iter().map(|child| child_row(state, child, t)))
            },
        ));
    }
    let count = state.work_count();
    if count > 0 {
        let label = if count == 1 {
            tr(lang, "バックグラウンドタスク1件").to_owned()
        } else {
            trf(lang, "バックグラウンドタスク{0}件", &[&count.to_string()])
        };
        let trigger = pill("composer-background-pill", t)
            .child(icon(&icons::TERMINAL, 14.0).color(t.foreground_muted))
            .child(text(label.clone()).font(type_scale::SM).color(t.foreground));
        pills.push(popover(
            state,
            t,
            layer,
            ShellMenu::BackgroundWork,
            label,
            trigger,
            || work_list(state, t),
        ));
    }
}

fn popover(
    state: &State,
    t: &Theme,
    layer: &mut Vec<El>,
    menu: ShellMenu,
    label: String,
    trigger: El,
    body: impl FnOnce() -> El,
) -> El {
    let open = state.open_menu == Some(menu);
    let key = if menu == ShellMenu::BackgroundWork {
        "background-work"
    } else {
        "subagents"
    };
    let trigger = trigger
        .role("button")
        .label(label.clone())
        .focusable(true)
        .hover_fill(t.surface2)
        .on_press(move |state: &mut State| {
            set_open_menu(state, (!open).then_some(menu));
            if !open && menu == ShellMenu::BackgroundWork {
                state.refresh_work();
            }
        });
    let mut panel = Popover::new(key)
        .trigger(trigger)
        .title(label)
        .open(open)
        .placement(Placement::TopStart)
        .width(400.0)
        .on_close(|state: &mut State| set_open_menu(state, None));
    if open {
        panel = panel.child(
            col()
                .key(format!("{key}-scroll"))
                .w_full()
                .max_h(320.0)
                .scroll(ScrollSpec::default())
                .child(body())
                .with_scroll_bar(t),
        );
    }
    panel.build(&theme::kit(t.dark), layer)
}

fn child_row(state: &State, child: ChildRow, t: &Theme) -> El {
    let lang = state.settings.lang();
    let id = child.id.clone();
    let (kind, glyph) = if child.provider {
        ("provider", &icons::WORKFLOW)
    } else {
        ("child", &icons::BOT)
    };
    let enabled = !child.provider || state.tracks.features.timeline;
    let mut details = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
        text(child.title.clone())
            .truncate()
            .font(type_scale::BASE)
            .color(t.foreground),
    );
    if let Some(subtitle) = &child.subtitle {
        details.push_child(
            text(subtitle.clone())
                .truncate()
                .font(type_scale::SM)
                .color(t.foreground_muted),
        );
    }
    let mut target = row()
        .key(format!("{kind}-row-{id}"))
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .padding(8.0)
        .radius(6.0)
        .label(child.title.clone())
        .help(child.title.clone())
        .child(icon(glyph, 16.0).color(t.foreground_muted))
        .child(details)
        .child(
            text(status_label(lang, child.status))
                .font(type_scale::SM)
                .color(t.foreground_muted),
        );
    let provider = child.provider;
    if enabled {
        target = target
            .role("button")
            .focusable(true)
            .hover_fill(t.interaction_highlight)
            .on_press(move |state: &mut State| state.open_child(&child));
    }
    let mut line = row().w_full().center_y().gap(6.0).child(target);
    if provider || !state.tracks.features.detach {
        return line;
    }
    let pending = state.track_pending(&id, false);
    let error = state.track_error(&id, false);
    let label = tr(
        lang,
        if pending {
            "切り離し中…"
        } else {
            "切り離す"
        },
    );
    line.push_child(action_button(
        format!("detach-{id}"),
        label,
        label,
        !pending,
        t.surface3,
        t.foreground,
        move |state, _| state.detach_child(&id),
    ));
    col()
        .w_full()
        .child(line)
        .children(error.map(|e| inline_error(e, t)))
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

fn work_list(state: &State, t: &Theme) -> El {
    let mut list = col().w_full().gap(8.0);
    if let Some(error) = state.work_error() {
        list.push_child(inline_error(error, t));
    } else if state.work_items().is_empty() {
        list.push_child(
            text(tr(state.settings.lang(), "読み込み中…"))
                .font(type_scale::SM)
                .color(t.foreground_muted),
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    list.children(
        state
            .work_items()
            .iter()
            .map(|item| work_row(state, item, now, t)),
    )
}

fn work_row(state: &State, item: &AgentBackgroundWorkItem, now: i64, t: &Theme) -> El {
    let title = item
        .description
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&item.kind);
    let mut details = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
        text(title.to_owned())
            .help(title.to_owned())
            .truncate()
            .font(type_scale::BASE)
            .color(t.foreground),
    );
    if let Some(command) = &item.command {
        details.push_child(
            text(command.clone())
                .truncate()
                .font(type_scale::CODE)
                .color(t.foreground_muted),
        );
    }
    let mut meta = item.kind.clone();
    if let Some(start) = iso_millis(&item.started_at) {
        meta.push_str(" · ");
        meta.push_str(&format_duration(now.saturating_sub(start)));
    }
    details.push_child(
        text(meta)
            .font(type_scale::META.features("'tnum' 1"))
            .color(t.foreground_muted),
    );
    let mut line = row().w_full().center_y().gap(8.0).child(details);
    if state.tracks.features.stop && item.can_stop == Some(true) && item.stop_token.is_some() {
        let pending = state.track_pending(&item.id, true);
        let label = tr(
            state.settings.lang(),
            if pending { "停止中…" } else { "停止" },
        );
        let task = item.clone();
        line.push_child(action_button(
            format!("stop-{}", item.id),
            label,
            label,
            !pending,
            t.status_danger_tint,
            t.status_danger,
            move |state, _| state.stop_work(&task),
        ));
    }
    col()
        .key(format!("work-row-{}", item.id))
        .w_full()
        .gap(4.0)
        .child(line)
        .children(
            state
                .track_error(&item.id, true)
                .map(|e| inline_error(e, t)),
        )
}
