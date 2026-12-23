//! 履歴: the agent history beside the sidebar (upstream's `/sessions` screen), including archived agents.

use rune::{El, ScrollSpec, col, el, icon, row, spacer, text};

use super::sidebar::{connection_status, sidebar_toggle};
use super::{Chrome, ScrollBarExt};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::sidebar_actions::{self, open_history_entry};
use crate::state::{HistoryEntry, HistoryState, State};
use crate::theme::{Theme, metrics, type_scale};
use rune_kit::TextInput;

const DAY_MS: i64 = 86_400_000;

fn midnight(ms: i64, offset: impl Fn(i64) -> i32) -> i64 {
    let shift = i64::from(offset(ms)) * 1000;
    let wall = (ms + shift).div_euclid(DAY_MS) * DAY_MS;
    // Try the previous day's offset first so a repeated midnight resolves
    // to its earlier occurrence. Verify it still applies at that instant.
    let prior = offset(wall - shift - DAY_MS);
    let candidate = wall - i64::from(prior) * 1000;
    if offset(candidate) == prior {
        candidate
    } else {
        wall - i64::from(offset(wall - shift)) * 1000
    }
}

fn section(lang: Lang, updated: &str, today: i64, offset: impl Fn(i64) -> i32) -> &'static str {
    let Some(ms) = crate::sidebar_model::iso_millis(updated) else {
        return tr(lang, "以前");
    };
    // agent-list compares elapsed hours for yesterday, then floors elapsed days.
    let elapsed = today - midnight(ms, offset);
    if elapsed <= 0 {
        tr(lang, "今日")
    } else if elapsed <= DAY_MS {
        tr(lang, "昨日")
    } else {
        match elapsed / DAY_MS {
            ..=7 => tr(lang, "今週"),
            8..=30 => tr(lang, "今月"),
            _ => tr(lang, "以前"),
        }
    }
}

#[test]
fn history_repeated_midnight_uses_first_instant() {
    use crate::sidebar_model::iso_millis;
    let first = iso_millis("2026-11-01T04:00:00Z").unwrap();
    let second = first + 3_600_000;
    let offset = |ms| if ms < second { -4 * 3600 } else { -5 * 3600 };
    assert_eq!(midnight(first, offset), first);
    assert_eq!(midnight(second, offset), first);
}

#[test]
fn history_local_dst_sections() {
    use crate::sidebar_model::iso_millis;
    let spring = iso_millis("2026-03-08T07:00:00Z").unwrap();
    let fall = iso_millis("2026-11-01T06:00:00Z").unwrap();
    let offset = |ms| {
        if (spring..fall).contains(&ms) {
            -4 * 3600
        } else {
            -5 * 3600
        }
    };
    let today = |at| midnight(iso_millis(at).unwrap(), offset);
    // Eight calendar days span 191 hours. A fixed summer offset also shifts
    // the late evening activity below into the next calendar day.
    let march = today("2026-03-10T12:00:00Z");
    assert_eq!(
        section(Lang::En, "2026-03-02T05:00:00Z", march, offset),
        "This week"
    );
    assert_eq!(
        section(Lang::En, "2026-03-02T04:30:00Z", march, offset),
        "This month"
    );
    // The previous midnight is 25 hours back, outside upstream's yesterday window.
    let november = today("2026-11-02T12:00:00Z");
    assert_eq!(
        section(Lang::En, "2026-11-01T18:00:00Z", november, offset),
        "This week"
    );
}

#[test]
fn history_local_date_sections() {
    let now = crate::sidebar_model::iso_millis("2026-12-15T15:01:00Z").unwrap();
    let at = "2026-12-15T14:59:00Z";
    let jst = |_| 9 * 3600;
    let today = midnight(now, jst);
    assert_eq!(section(Lang::Ja, at, today, jst), "昨日");
    assert_eq!(section(Lang::Ja, at, midnight(now, |_| 0), |_| 0), "今日");
    for (date, label) in [
        ("12-09", "今週"),
        ("12-08", "今月"),
        ("11-16", "今月"),
        ("11-15", "以前"),
    ] {
        assert_eq!(
            section(Lang::Ja, &format!("2026-{date}T00:00:00+09:00"), today, jst),
            label
        );
    }
}

pub(super) fn history_pane(state: &State, t: &Theme, chrome: Chrome) -> El {
    let lang = state.settings.lang();
    let sidebar_visible = state.sidebar_visible();
    let leading = if sidebar_visible {
        12.0
    } else {
        chrome.content_start()
    };
    let mut header = row()
        .key("history-header")
        .role("toolbar")
        .label(tr(lang, "履歴"))
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pl(leading)
        .pr(chrome.content_end(12.0))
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
            text(tr(lang, "履歴"))
                .key("history-title")
                .font(type_scale::base_light())
                .color(t.foreground),
        )
        .child(spacer());
    let search = TextInput::new(&state.history_controls.query)
        .label(tr(lang, "履歴を検索"))
        .placeholder(tr(lang, "履歴を検索..."))
        .leading_icon(&icons::SEARCH)
        .width(None)
        .on_edit(|s: &mut State| &mut s.history_controls.query)
        .on_change(sidebar_actions::history_changed)
        .build(&crate::theme::kit(t.dark));
    let archives = &state.history_controls.recovery.rows;
    let has_archives = sidebar_actions::archives_supported(state) && !archives.is_empty();
    let body = match &state.history {
        HistoryState::NotLoaded | HistoryState::Loading => {
            message("history-loading", tr(lang, "読み込み中..."), t)
        }
        HistoryState::Failed(error) => message(
            "history-error",
            &trf(lang, "履歴を読み込めませんでした: {0}", &[error]),
            t,
        ),
        HistoryState::Loaded(entries)
            if entries.is_empty() && state.history_controls.next.is_none() =>
        {
            message("history-empty", tr(lang, "セッションがまだありません"), t)
        }
        HistoryState::Loaded(entries) => {
            let mut list = super::content_width(
                col()
                    .key("history-list")
                    .role("list")
                    .label(tr(lang, "履歴")),
            )
            .gap(2.0);
            let now = state.history_controls.scene_now_ms.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64
            });
            let offset = |ms| match state.history_controls.scene_now_ms {
                Some(_) => (state.history_controls.offset_minutes * 60) as i32,
                None => rune::LocalTime::at(ms).offset,
            };
            let today = midnight(now, offset);
            let mut previous = None;
            for entry in entries {
                let label = section(lang, &entry.updated, today, offset);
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
                let line = history_row(lang, entry, t);
                if let Some(id) = sidebar_actions::recoverable_entry(state, entry) {
                    list.push_child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(6.0)
                            .child(line.grow(1.0).shrink().min_w(0.0))
                            .child(restore_button(
                                state,
                                id,
                                format!("history-restore-agent-{}", entry.agent_id),
                                t,
                            )),
                    );
                } else {
                    list.push_child(line);
                }
            }
            if state.history_controls.next.is_some() {
                let busy = state.history_controls.request.is_some();
                list.push_child(
                    el().key("history-more")
                        .role("button")
                        .label(tr(lang, "さらに読み込む"))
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
                                tr(lang, "読み込み中...")
                            } else {
                                tr(lang, "さらに読み込む")
                            })
                            .font(type_scale::base())
                            .color(t.foreground),
                        ),
                );
            }
            list
        }
    };
    let body = if has_archives || matches!(state.history, HistoryState::Loaded(_)) {
        let mut scroll = col()
            .key("history-scroll")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .px(16.0)
            .py(12.0)
            .scroll(ScrollSpec::default());
        if has_archives {
            let mut section = super::content_width(
                col()
                    .key("history-archives")
                    .role("list")
                    .label(tr(lang, "アーカイブ済みのワークスペース")),
            )
            .gap(2.0)
            .child(
                text(tr(lang, "アーカイブ済みのワークスペース"))
                    .role("heading")
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .px(10.0)
                    .py(8.0),
            );
            for ws in archives {
                section.push_child(
                    row()
                        .role("listitem")
                        .center_y()
                        .w_full()
                        .gap(10.0)
                        .pl(10.0)
                        .child(icon(&icons::ARCHIVE, metrics::ICON_SM).color(t.foreground_muted))
                        .child(
                            text(ws.name.clone())
                                .font(type_scale::base())
                                .color(t.foreground)
                                .shrink()
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(
                            text(ws.project_name.or_empty().to_owned())
                                .font(type_scale::sm())
                                .color(t.foreground_muted)
                                .shrink()
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(spacer())
                        .child(
                            text(sidebar_actions::display_timestamp(&ws.archived_at))
                                .font(type_scale::sm())
                                .color(t.foreground_extra_muted),
                        )
                        .child(restore_button(
                            state,
                            &ws.workspace_id,
                            format!("history-restore-workspace-{}", ws.workspace_id),
                            t,
                        )),
                );
            }
            scroll.push_child(section);
        }
        scroll.child(body).with_scroll_bar(t)
    } else {
        body
    };
    col()
        .key("history-pane")
        .role("region")
        .label(tr(lang, "履歴"))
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

fn restore_button(state: &State, id: &str, key: String, t: &Theme) -> El {
    let lang = state.settings.lang();
    let pending = &state.history_controls.recovery.restoring;
    let label = if pending.as_ref().is_some_and(|(target, _)| target == id) {
        tr(lang, "アーカイブを解除中")
    } else {
        tr(lang, "アーカイブを解除")
    };
    let id = id.to_owned();
    el().key(key)
        .role("button")
        .label(tr(lang, "ワークスペースを復元"))
        .focusable(true)
        .disabled(pending.is_some())
        .radius(6.0)
        .px(10.0)
        .py(7.0)
        .hover_fill(t.surface_hover)
        .on_press(move |state: &mut State| sidebar_actions::recover_workspace(state, &id))
        .child(text(label).font(type_scale::sm()).color(t.foreground))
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

fn history_row(lang: Lang, entry: &HistoryEntry, t: &Theme) -> El {
    // Live history arrives with the bridge's Japanese status labels.
    let status = ["起動中", "アイドル", "実行中", "エラー", "クローズ"]
        .into_iter()
        .find(|&key| key == entry.status_label)
        .map(|key| tr(lang, key))
        .unwrap_or(&entry.status_label);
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
            text(status.to_owned())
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
            text(tr(lang, "アーカイブ済み"))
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
        .label(format!("{}, {}, {}", entry.title, entry.provider, status))
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(10.0)
        .radius(8.0)
        .child(
            el().size(20.0, 20.0)
                .center()
                .child(crate::plugin_icons::agent_provider_glyph(
                    &entry.provider,
                    None,
                    metrics::ICON_MD,
                    t.foreground_muted,
                )),
        )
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

#[test]
fn english_history() {
    let mut state = State::default();
    state.settings.set_language("en");
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.update(|state, _| crate::sidebar_actions::open_history(state));
    rt.frame(0.016);
    let tree = rt.accessibility_tree();
    assert!(tree.nodes.iter().any(
        |(_, node)| node.author_id() == Some("history-pane") && node.label() == Some("History")
    ));
    assert_eq!(section(Lang::En, "", 0, |_| 0), "Older");
}
