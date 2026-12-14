//! 履歴: the agent history beside the sidebar (upstream's `/sessions` screen), from a
//! `fetch_agents` read that includes archived agents.

use rune::{El, ScrollSpec, col, el, icon, row, spacer, text};

use super::Chrome;
use super::sidebar::sidebar_toggle;
use super::workspace::provider_icon;
use crate::icons;
use crate::sidebar_actions::open_history_entry;
use crate::state::{HistoryEntry, HistoryState, State};
use crate::theme::{Theme, metrics, type_scale};

pub(super) fn history_pane(state: &State, t: &Theme, chrome: Chrome) -> El {
    let leading = if state.sidebar_open {
        12.0
    } else {
        chrome.content_start()
    };
    let mut header = row()
        .key("history-header")
        .role("toolbar")
        .label("履歴")
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pl(leading)
        .pr(12.0)
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag();
    if !state.sidebar_open {
        header.push_child(sidebar_toggle(state, t));
    }
    let header = header
        .child(
            text("履歴")
                .key("history-title")
                .font(type_scale::BASE_LIGHT)
                .color(t.foreground),
        )
        .child(spacer());
    let body = match &state.history {
        HistoryState::NotLoaded | HistoryState::Loading => {
            message("history-loading", "読み込み中...", t)
        }
        HistoryState::Failed(error) => message(
            "history-error",
            &format!("履歴を読み込めませんでした: {error}"),
            t,
        ),
        HistoryState::Loaded(entries) if entries.is_empty() => {
            message("history-empty", "セッションがまだありません", t)
        }
        HistoryState::Loaded(entries) => {
            let mut list = col()
                .key("history-list")
                .role("list")
                .label("履歴")
                .w_full()
                .max_w(metrics::CONTENT_MAX_WIDTH)
                .gap(2.0);
            for entry in entries {
                list.push_child(history_row(state, entry, t));
            }
            col()
                .key("history-scroll")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .px(16.0)
                .py(12.0)
                .scroll(ScrollSpec::default())
                .child(list)
        }
    };
    col()
        .key("history-pane")
        .role("region")
        .label("履歴")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0)
        .child(header)
        .child(body)
}

fn message(key: &str, value: &str, t: &Theme) -> El {
    col().key(key).w_full().grow(1.0).center().child(
        text(value.to_owned())
            .font(type_scale::BASE)
            .color(t.foreground_muted)
            .max_w(480.0)
            .wrap(),
    )
}

fn history_row(state: &State, entry: &HistoryEntry, t: &Theme) -> El {
    let listed = state.workspaces.iter().any(|workspace| {
        workspace
            .agents
            .iter()
            .any(|agent| agent.id == entry.agent_id)
    });
    let mut detail = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            text(entry.provider.clone())
                .font(type_scale::SM)
                .color(t.foreground_muted),
        )
        .child(
            text("·")
                .font(type_scale::SM)
                .color(t.foreground_extra_muted),
        )
        .child(
            text(entry.status_label.clone())
                .font(type_scale::SM)
                .color(t.foreground_muted),
        );
    if entry.archived {
        detail.push_child(
            text("·")
                .font(type_scale::SM)
                .color(t.foreground_extra_muted),
        );
        detail.push_child(
            text("アーカイブ済み")
                .font(type_scale::SM)
                .color(t.foreground_extra_muted),
        );
    }
    let detail = detail
        .child(
            text("·")
                .font(type_scale::SM)
                .color(t.foreground_extra_muted),
        )
        .child(
            text(entry.cwd.clone())
                .font(type_scale::SM)
                .color(t.foreground_extra_muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    let agent_id = entry.agent_id.clone();
    let mut line = row()
        .key(format!("history-entry-{}", entry.agent_id))
        .role("listitem")
        .label(format!(
            "{}, {}, {}",
            entry.title, entry.provider, entry.status_label
        ))
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(10.0)
        .radius(8.0)
        .child(el().size(20.0, 20.0).center().child(
            icon(provider_icon(&entry.provider), metrics::ICON_MD).color(t.foreground_muted),
        ))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(entry.title.clone())
                        .font(type_scale::BASE)
                        .color(if entry.archived {
                            t.foreground_muted
                        } else {
                            t.foreground
                        })
                        .w_full()
                        .truncate(),
                )
                .child(detail),
        )
        .child(
            text(entry.updated.clone())
                .font(type_scale::SM)
                .color(t.foreground_extra_muted),
        );
    if entry.archived {
        line = line.child(icon(&icons::ARCHIVE, metrics::ICON_SM).color(t.foreground_extra_muted));
    }
    if listed {
        line.focusable(true)
            .hover_fill(t.surface_hover)
            .on_press(move |state: &mut State| open_history_entry(state, &agent_id))
    } else {
        line
    }
}
