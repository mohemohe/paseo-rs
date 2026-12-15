//! 履歴: the agent history beside the sidebar (upstream's `/sessions` screen), including archived agents.

use rune::{El, ScrollSpec, col, el, icon, row, spacer, text};

use super::Chrome;
use super::sidebar::{connection_status, sidebar_toggle};
use super::workspace::provider_icon;
use crate::icons;
use crate::sidebar_actions::{self, open_history_entry};
use crate::state::{HistoryEntry, HistoryState, State};
use crate::theme::{Theme, metrics, type_scale};
use rune_kit::TextInput;

fn section(updated: &str, now_ms: i64, offset_minutes: i64) -> &'static str {
    let Some(ms) = crate::sidebar_model::iso_millis(updated) else {
        return "それ以前";
    };
    let day = |time: i64| (time + offset_minutes * 60_000).div_euclid(86_400_000);
    match day(now_ms) - day(ms) {
        ..=0 => "今日",
        1 => "昨日",
        2..=7 => "今週",
        8..=30 => "今月",
        _ => "それ以前",
    }
}

#[test]
fn history_local_date_sections() {
    let now = crate::sidebar_model::iso_millis("2026-12-15T15:01:00Z").unwrap();
    let at = "2026-12-15T14:59:00Z";
    assert_eq!(section(at, now, 540), "昨日");
    assert_eq!(section(at, now, 0), "今日");
    for (date, label) in [
        ("12-09", "今週"),
        ("12-08", "今月"),
        ("11-16", "今月"),
        ("11-15", "それ以前"),
    ] {
        assert_eq!(
            section(&format!("2026-{date}T00:00:00+09:00"), now, 540),
            label
        );
    }
}

pub(super) fn history_pane(state: &State, t: &Theme, chrome: Chrome) -> El {
    let sidebar_visible = state.sidebar_visible();
    let leading = if sidebar_visible {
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
    if !sidebar_visible {
        header.push_child(sidebar_toggle(state, t));
        header.push_child(connection_status(state, t));
    }
    let header = header
        .child(
            text("履歴")
                .key("history-title")
                .font(type_scale::base_light())
                .color(t.foreground),
        )
        .child(spacer());
    let search = TextInput::new(&state.history_controls.query)
        .label("履歴を検索")
        .placeholder("履歴を検索...")
        .leading_icon(&icons::SEARCH)
        .width(None)
        .on_edit(|s: &mut State| &mut s.history_controls.query)
        .on_change(sidebar_actions::history_changed)
        .build(&crate::theme::kit(t.dark));
    let body = match &state.history {
        HistoryState::NotLoaded | HistoryState::Loading => {
            message("history-loading", "読み込み中...", t)
        }
        HistoryState::Failed(error) => message(
            "history-error",
            &format!("履歴を読み込めませんでした: {error}"),
            t,
        ),
        HistoryState::Loaded(entries)
            if entries.is_empty() && state.history_controls.next.is_none() =>
        {
            message("history-empty", "セッションがまだありません", t)
        }
        HistoryState::Loaded(entries) => {
            let mut list =
                super::content_width(col().key("history-list").role("list").label("履歴")).gap(2.0);
            let now = state.history_controls.scene_now_ms.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64
            });
            let mut previous = None;
            for entry in entries {
                let label = section(&entry.updated, now, state.history_controls.offset_minutes);
                if previous != Some(label) {
                    list.push_child(
                        text(label)
                            .role("heading")
                            .font(type_scale::sm())
                            .color(t.foreground_muted)
                            .px(10.0)
                            .py(8.0),
                    );
                    previous = Some(label);
                }
                list.push_child(history_row(entry, t));
            }
            if state.history_controls.next.is_some() {
                let busy = state.history_controls.request.is_some();
                list.push_child(
                    el().key("history-more")
                        .role("button")
                        .label("さらに読み込む")
                        .w_full()
                        .py(10.0)
                        .center()
                        .radius(8.0)
                        .hover_fill(t.surface_hover)
                        .focusable(true)
                        .disabled(busy)
                        .on_press(sidebar_actions::load_more)
                        .child(
                            text(if busy {
                                "読み込み中..."
                            } else {
                                "さらに読み込む"
                            })
                            .font(type_scale::base())
                            .color(t.foreground),
                        ),
                );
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
        .children(
            state
                .visible_error
                .as_ref()
                .map(|e| super::error_banner(e, t)),
        )
        .children(
            (!state.live_mode || state.history_controls.search_supported).then(|| {
                el().key("history-search")
                    .w_full()
                    .px(16.0)
                    .py(8.0)
                    .child(search)
            }),
        )
        .child(body)
}

fn message(key: &str, value: &str, t: &Theme) -> El {
    col().key(key).w_full().grow(1.0).center().child(
        text(value.to_owned())
            .font(type_scale::base())
            .color(t.foreground_muted)
            .max_w(480.0)
            .wrap(),
    )
}

fn history_row(entry: &HistoryEntry, t: &Theme) -> El {
    let archived = entry.archived;
    let mut detail = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            text(entry.provider.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
        .child(
            text("·")
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        )
        .child(
            text(entry.status_label.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    if entry.archived {
        detail.push_child(
            text("·")
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
        detail.push_child(
            text("アーカイブ済み")
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
    }
    let detail = detail
        .child(
            text("·")
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        )
        .child(
            text(entry.cwd.clone())
                .font(type_scale::sm())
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
                        .font(type_scale::base())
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
            text(sidebar_actions::display_timestamp(&entry.updated))
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
    if entry.archived {
        line = line.child(icon(&icons::ARCHIVE, metrics::ICON_SM).color(t.foreground_extra_muted));
    }
    line.focusable(true)
        .hover_fill(t.surface_hover)
        .on_press(move |state: &mut State| open_history_entry(state, &agent_id, archived))
}
