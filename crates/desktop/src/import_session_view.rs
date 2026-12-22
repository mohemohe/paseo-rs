//! セッションをインポート. Like the command center, keep the search field outside the scroll area.

use crate::i18n::{Lang, tr, trf};
use paseo_protocol::{RecentProviderSessionDescriptor, RequiredNullable};
use rune::{El, ScrollSpec, col, row, spacer, text};
use rune_kit::{Dialog, Kit, TextInput};

use crate::icons;
use crate::import_session::{self, ImportSession, TITLE};
use crate::sidebar_model::iso_millis;
use crate::state::State;
use crate::theme::{Theme, type_scale};
use crate::view::{ScrollBarExt, action_button, icon_button};

pub(crate) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let Some(sheet) = &state.import_session else {
        return;
    };
    let ready = state.is_connected() && state.import_supported;
    let busy = sheet.pending.is_some();
    let header = sheet_header(lang, sheet, ready, t);
    let mut body = col().key("import-session").w_full().child(header);
    if ready && state.import_search {
        body.push_child(
            row()
                .w_full()
                .px(8.)
                .py(4.)
                .border_sides([0., 0., 1., 0.], t.border)
                .child(
                    TextInput::new(&sheet.query)
                        .label(tr(lang, "セッションを検索"))
                        .placeholder(tr(lang, "セッションを検索..."))
                        .leading_icon(&icons::SEARCH)
                        .plain()
                        .width(None)
                        .autofocus()
                        .read_only(busy)
                        .on_edit(|state: &mut State| {
                            &mut state.import_session.get_or_insert_default().query
                        })
                        .on_change(import_session::query_changed)
                        .build(kit)
                        .key("import-session-search"),
                ),
        );
    }
    add_results(&mut body, state, sheet, t);
    Dialog::new("import-session-dialog", tr(lang, TITLE))
        .open(true)
        .header(false)
        .width(580.)
        .fit()
        .click_outside(!busy)
        .child(body)
        .on_close(import_session::close)
        .build(kit, layer);
}

fn sheet_header(lang: Lang, sheet: &ImportSession, ready: bool, t: &Theme) -> El {
    let busy = sheet.pending.is_some();
    let mut header = row()
        .w_full()
        .center_y()
        .gap(6.)
        .px(14.)
        .py(10.)
        .child(
            text(tr(lang, TITLE))
                .font(type_scale::lg())
                .color(t.foreground),
        )
        .child(spacer());
    if ready {
        if sheet.workspace.is_some() {
            let scope = if sheet.scoped {
                tr(lang, "このワークスペース")
            } else {
                match lang {
                    Lang::Ja => "すべて",
                    Lang::En => "All",
                }
            };
            let change = if sheet.scoped {
                tr(lang, "すべて表示")
            } else {
                tr(lang, "このワークスペース")
            };
            header.push_child(text(scope).font(type_scale::sm()).color(t.foreground_muted));
            header.push_child(action_button(
                "import-session-scope",
                change,
                change,
                !busy,
                t.surface2,
                t.foreground,
                import_session::toggle_scope,
            ));
        }
        header.push_child(
            icon_button(
                "import-session-refresh",
                &icons::ROTATE_CW,
                tr(lang, "セッションを更新"),
                28.,
                16.,
                t.foreground_muted,
                t,
            )
            .disabled(busy || sheet.loading)
            .on_press_tx(import_session::refresh),
        );
    }
    header.push_child(
        icon_button(
            "import-session-close",
            &icons::X,
            tr(lang, "閉じる"),
            28.,
            16.,
            t.foreground_muted,
            t,
        )
        .disabled(busy)
        .on_press(import_session::close),
    );
    header
}

fn add_results(body: &mut El, state: &State, sheet: &ImportSession, t: &Theme) {
    let lang = state.settings.lang();
    if !state.is_connected() {
        body.push_child(message(
            tr(
                lang,
                "セッションをインポートするにはホストに接続してください",
            ),
            false,
            t,
        ));
    } else if !state.import_supported {
        body.push_child(message(
            tr(
                lang,
                "セッションをインポートするにはホストを更新してください。",
            ),
            false,
            t,
        ));
    } else {
        if sheet.failed_import {
            body.push_child(message(
                tr(lang, "選択したセッションをインポートできませんでした。"),
                true,
                t,
            ));
        }
        if sheet.failed_list {
            body.push_child(message(
                tr(lang, "最近のセッションを読み込めませんでした"),
                true,
                t,
            ));
        }
        for error in &sheet.errors {
            let provider = if error.provider == "claude" {
                "Claude Code"
            } else {
                &error.provider
            };
            body.push_child(
                message(
                    trf(lang, "{0} のセッションを読み込めませんでした", &[provider]),
                    true,
                    t,
                )
                .help(error.message.clone()),
            );
        }
        if sheet.loading {
            body.push_child(message(
                tr(lang, "最近のセッションを読み込み中..."),
                false,
                t,
            ));
        } else if sheet.entries.is_empty() && !sheet.failed_list && sheet.errors.is_empty() {
            let empty = if !sheet.query.text.trim().is_empty() {
                tr(lang, "検索に一致するセッションがありません。")
            } else if sheet.filtered > 0 {
                tr(
                    lang,
                    "最近のセッションはすでにすべてインポートされています。",
                )
            } else {
                tr(lang, "インポートする最近のセッションがありません。")
            };
            body.push_child(message(empty, false, t));
        }
        if !sheet.entries.is_empty() || sheet.more {
            let now = state.history_controls.scene_now_ms.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64
            });
            let mut list = col().role("list").label(tr(lang, TITLE)).w_full().gap(2.);
            for (index, entry) in sheet.entries.iter().enumerate() {
                list.push_child(session_row(lang, entry, index, sheet, now, t));
            }
            if sheet.more {
                list.push_child(
                    action_button(
                        "import-session-load-more",
                        tr(lang, "さらに読み込む"),
                        tr(lang, "さらに読み込む"),
                        sheet.pending.is_none() && !sheet.loading,
                        t.surface2,
                        t.foreground,
                        import_session::load_more,
                    )
                    .w_full(),
                );
            }
            body.push_child(
                col()
                    .key("import-session-scroll")
                    .w_full()
                    .max_h(380.)
                    .padding(6.)
                    .scroll(ScrollSpec::default())
                    .child(list)
                    .with_scroll_bar(t),
            );
        }
    }
}

fn message(label: impl Into<String>, error: bool, t: &Theme) -> El {
    text(label.into())
        .role(if error { "alert" } else { "status" })
        .w_full()
        .wrap()
        .px(16.)
        .py(12.)
        .font(type_scale::base())
        .color(if error {
            t.status_danger
        } else {
            t.foreground_muted
        })
}

fn session_labels(lang: Lang, entry: &RecentProviderSessionDescriptor) -> (&str, &str) {
    fn trimmed(value: &RequiredNullable<String>) -> Option<&str> {
        value.0.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    let first = trimmed(&entry.first_prompt_preview);
    (
        trimmed(&entry.title)
            .or(first)
            .unwrap_or(tr(lang, "無題のセッション")),
        trimmed(&entry.last_prompt_preview)
            .or(first)
            .unwrap_or(tr(lang, "プロンプトのプレビューなし")),
    )
}

fn activity_label(lang: Lang, date: &str, now: i64) -> String {
    let Some(ms) = iso_millis(date) else {
        return String::new();
    };
    let minutes = now.saturating_sub(ms) / 60_000;
    match minutes {
        ..=0 => tr(lang, "たった今").into(),
        1..=59 => trf(lang, "{0}分前", &[&minutes.to_string()]),
        60..=1439 => trf(lang, "{0}時間前", &[&(minutes / 60).to_string()]),
        _ => trf(lang, "{0}日前", &[&(minutes / 1440).to_string()]),
    }
}

fn session_row(
    lang: Lang,
    entry: &RecentProviderSessionDescriptor,
    index: usize,
    sheet: &ImportSession,
    now: i64,
    t: &Theme,
) -> El {
    let (title, preview) = session_labels(lang, entry);
    let importing = sheet.pending == Some(index);
    let enabled = sheet.pending.is_none() && !sheet.loading;
    let status = if importing {
        tr(lang, "インポート中...").into()
    } else {
        activity_label(lang, &entry.last_activity_at, now)
    };
    let heading = row()
        .w_full()
        .center_y()
        .gap(8.)
        .child(
            text(title.to_owned())
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate()
                .font(type_scale::base_medium())
                .color(t.foreground),
        )
        .child(
            text(status)
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    let details = col()
        .grow(1.)
        .shrink()
        .min_w(0.)
        .gap(3.)
        .child(heading)
        .child(
            text(preview.to_owned())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .truncate(),
        )
        .child(
            text(entry.cwd.clone())
                .font(type_scale::sm())
                .color(t.foreground_extra_muted)
                .truncate(),
        );
    let button = row()
        .key(format!("import-session-row-{index}"))
        .role("button")
        .label(format!(
            "{} · {title} · {}",
            entry.provider_label, entry.cwd
        ))
        .disabled(!enabled)
        .focusable(enabled)
        .w_full()
        .gap(10.)
        .px(10.)
        .py(9.)
        .radius(8.)
        .child(
            crate::plugin_icons::agent_provider_glyph(
                &entry.provider_id,
                None,
                18.,
                t.foreground_muted,
            )
            .help(entry.provider_label.clone()),
        )
        .child(details);
    if enabled {
        button
            .hover_fill(t.surface_hover)
            .on_press_tx(move |state: &mut State, tx| import_session::select(state, tx, index))
    } else {
        button
    }
}

pub(crate) fn scene(state: &mut State) {
    crate::scenes::default_scene(state);
    state.import_supported = true;
    state.import_search = true;
    state.history_controls.scene_now_ms = iso_millis("2026-12-15T12:00:00Z");
    let cwd = state.selected_workspace().unwrap().path.clone();
    let sheet = state.import_session.get_or_insert_default();
    sheet.workspace = Some((state.selected_workspace.clone(), cwd.clone()));
    sheet.scoped = true;
    for (title, prompt, time) in [
        (
            "ワークスペースの履歴",
            "最近使ったセッションを一覧で表示してください。",
            "11:52",
        ),
        (
            "Improve keyboard navigation",
            "Keep the search field focused when switching tabs.",
            "09:00",
        ),
        (
            "テーマの調整",
            "ライトテーマでも選択中の行を見やすくする",
            "07:30",
        ),
    ] {
        sheet.entries.push(RecentProviderSessionDescriptor {
            provider_id: "claude".into(),
            provider_label: "Claude Code".into(),
            provider_handle_id: time.into(),
            cwd: cwd.clone(),
            title: RequiredNullable::value(title.into()),
            first_prompt_preview: RequiredNullable::value(prompt.into()),
            last_prompt_preview: RequiredNullable::null(),
            last_activity_at: format!("2026-12-15T{time}:00Z"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_session_labels_trim_and_fall_back_independently() {
        let mut state = State::default();
        scene(&mut state);
        let entry = &mut state.import_session.as_mut().unwrap().entries[0];
        entry.title = RequiredNullable::value("  title  ".into());
        entry.first_prompt_preview = RequiredNullable::value(" first ".into());
        entry.last_prompt_preview = RequiredNullable::value(" last ".into());
        assert_eq!(session_labels(Lang::Ja, entry), ("title", "last"));
        entry.title = RequiredNullable::value(" ".into());
        entry.last_prompt_preview = RequiredNullable::null();
        assert_eq!(session_labels(Lang::Ja, entry), ("first", "first"));
        entry.first_prompt_preview = RequiredNullable::null();
        assert_eq!(
            session_labels(Lang::Ja, entry),
            ("無題のセッション", "プロンプトのプレビューなし")
        );
    }

    #[test]
    fn import_session_search_requires_feature_but_rows_do_not() {
        let mut state = State::default();
        scene(&mut state);
        state.import_search = false;
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("import-session-search").is_none());
        assert!(rt.find("import-session-row-0").is_some());
        assert!(rt.find("import-session-refresh").is_some());
    }
}
