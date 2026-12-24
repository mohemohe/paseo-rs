//! Workspace explorer and its native Files tab.
use super::{ScrollBarExt, action_button, icon_button, with_tab_wheel_scroll};
use crate::explorer::Action;
use crate::i18n::{Lang, tr, trf};
use crate::{
    State,
    explorer::{
        ChangesSurface, ExplorerTab, Kind, Listing, Model, PendingDiscard, ROOT, Row, Sort,
        visible_rows,
    },
    icons,
    plugin_view::PluginPalette,
    preferences::OpenSource,
    theme::{Theme, type_scale},
};
use paseo_protocol::CheckoutDiffMode;
use rune::{Color, El, Key, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{Dialog, Kit, Menu, MenuItem, TextInput, context_menu};

/// Asks before a tab with unsaved changes closes.
fn discard_tab_dialog(
    lang: Lang,
    title: &str,
    resolve: fn(&mut State, bool),
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) {
    let message = "「{0}」には未保存の変更があります。閉じると下書きが破棄されます。";
    Dialog::new("tab-confirm", tr(lang, "未保存の変更"))
        .open(true)
        .width(480.)
        .fit()
        .child(
            text(trf(lang, message, &[title]))
                .wrap()
                .w_full()
                .color(t.foreground),
        )
        .footer(
            row()
                .gap(8.)
                .child(action_button(
                    "tab-cancel",
                    tr(lang, "キャンセル"),
                    tr(lang, "キャンセル"),
                    true,
                    t.surface3,
                    t.foreground,
                    move |s, _| resolve(s, false),
                ))
                .child(action_button(
                    "tab-archive",
                    tr(lang, "保存せずに閉じる"),
                    tr(lang, "保存せずに閉じる"),
                    true,
                    t.destructive,
                    Color::WHITE,
                    move |s, _| resolve(s, true),
                )),
        )
        .on_close(move |s: &mut State| resolve(s, false))
        .build(kit, layer);
}

/// `available` is the width the Explorer shares with the workspace, unless it covers it.
pub(super) fn panel(
    s: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    available: Option<f32>,
) -> El {
    let overlay = available.is_none();
    let lang = s.settings.lang();
    if let Some(pending) = &s.file_discard {
        let resolve = State::resolve_file_discard;
        discard_tab_dialog(lang, &pending.path, resolve, t, kit, layer);
        if !pending.explorer_was_open {
            return el().w(0.);
        }
    }
    if let Some((_, tab)) = &s.explorer_discard {
        let panel = s.explorer_agent_panel(tab);
        let title = panel.map_or(&tab.1.panel_id, |panel| &panel.title);
        let resolve = State::resolve_explorer_discard;
        discard_tab_dialog(lang, title, resolve, t, kit, layer);
    }
    let current = s.explorer_tab();
    let tab = |key: String, title: String, glyph: El, id: ExplorerTab| {
        let active = current == id;
        let mut button = row()
            .key(key)
            .role("button")
            .label(title.clone())
            .h(30.)
            .px(8.)
            .radius(5.)
            .center_y()
            .gap(6.)
            .hover_fill(t.surface_hover)
            .child(glyph)
            .child(text(title).font(type_scale::base()).color(if active {
                t.foreground
            } else {
                t.foreground_muted
            }));
        if active {
            button = button.fill(t.surface_selected);
        }
        button.on_press(move |s: &mut State| s.select_explorer_tab(id.clone()))
    };
    let mut tabs = row()
        .key("explorer-tab-scroll")
        .h(36.)
        .w_full()
        .px(4.)
        .center_y()
        .scroll_x()
        .child(tab(
            "explorer-tab-files".into(),
            tr(lang, "ファイル").into(),
            icon(&icons::FOLDER, 16.).color(t.foreground),
            ExplorerTab::Files,
        ))
        .child(tab(
            "explorer-tab-changes".into(),
            tr(lang, "変更").into(),
            icon(&icons::GIT_BRANCH, 16.).color(t.foreground),
            ExplorerTab::Changes,
        ));
    let mut body = col().grow(1.).min_h(0.).w_full();
    if let Some(pull_request) = s.selected_pull_request() {
        let (glyph, _) = super::pull_request::glyph(pull_request, t);
        let number = pull_request.number.map(|number| number.to_string());
        let mut button = tab(
            "explorer-tab-pull-request".into(),
            number.unwrap_or_else(|| "—".into()),
            icon(glyph, 16.).color(t.foreground),
            ExplorerTab::PullRequest,
        );
        button = button
            .label(tr(lang, "プルリクエストの詳細"))
            .on_press(move |s: &mut State| s.open_pull_request(overlay));
        tabs.push_child(button);
        if current == ExplorerTab::PullRequest {
            body = body.child(super::pull_request::panel(s, pull_request, t));
        }
    }
    if current == ExplorerTab::Files {
        let empty = Model::default();
        let model = s.explorer_model().unwrap_or(&empty);
        body = body
            .child(toolbar(s, model, t))
            .child(search_field(model, t, kit));
        if let Some(error) = &model.error {
            body = body.child(error_row(lang, error, t));
        }
        body = body.child(tree(s, model, t, kit, layer, overlay));
        if let Some(path) = &model.pending_delete
            && let Some(entry) = model.entry(path)
        {
            let title = if entry.kind == Kind::Directory {
                tr(lang, "フォルダを削除しますか？")
            } else {
                tr(lang, "ファイルを削除しますか？")
            };
            Dialog::new("explorer-delete", title)
                .open(true)
                .width(440.)
                .fit()
                .child(
                    text(trf(lang, "「{0}」は完全に削除されます。", &[&entry.name]))
                        .wrap()
                        .w_full()
                        .color(t.foreground),
                )
                .footer(
                    row()
                        .gap(8.)
                        .child(action_button(
                            "explorer-cancel",
                            tr(lang, "キャンセル"),
                            tr(lang, "キャンセル"),
                            true,
                            t.surface3,
                            t.foreground,
                            |s, _| s.explorer_cancel_delete(),
                        ))
                        .child(action_button(
                            "explorer-confirm",
                            tr(lang, "削除"),
                            tr(lang, "削除"),
                            true,
                            t.destructive,
                            Color::WHITE,
                            |s, _| s.explorer_confirm_delete(),
                        )),
                )
                .on_close(State::explorer_cancel_delete)
                .build(kit, layer);
        }
    }
    if current == ExplorerTab::Changes {
        body = body.child(
            row()
                .w_full()
                .h(36.)
                .px(8.)
                .center_y()
                .child(comparison_menu(s, ChangesSurface::List, t, kit, layer))
                .child(spacer())
                .child(
                    icon_button(
                        "explorer-refresh",
                        &icons::ROTATE_CW,
                        tr(lang, "変更を更新"),
                        28.,
                        16.,
                        t.foreground_muted,
                        t,
                    )
                    .on_press(State::explorer_refresh),
                ),
        );
        if let Some(error) = s.explorer_model().and_then(|m| m.error.as_ref()) {
            body = body.child(error_row(lang, error, t));
        }
        discard_dialog(s, ChangesSurface::List, t, kit, layer);
        body = body.child(changes(s, t, kit, layer, overlay));
    }
    for p in s.explorer_plugin_panels() {
        tabs.push_child(tab(
            format!("explorer-tab-{}-{}", p.plugin_id, p.panel_id),
            p.tab_title(),
            crate::plugin_icons::glyph(s, p.icon.as_ref(), 16., t.foreground),
            ExplorerTab::Plugin {
                plugin_id: p.plugin_id.clone(),
                panel_id: p.panel_id.clone(),
                agent_id: None,
            },
        ));
    }
    for opened @ (plugin, target) in s.open_explorer_agent_tabs() {
        let Some(agent) = &target.agent_id else {
            continue;
        };
        let panel_id = &target.panel_id;
        let panel = s.plugin_panel(plugin, panel_id, Some(agent), "explorer");
        let key = format!("{plugin}:{panel_id}:agent:{agent}");
        tabs.push_child(tab(
            format!("explorer-tab-{key}"),
            panel.map_or_else(|| panel_id.clone(), |p| p.tab_title()),
            crate::plugin_icons::glyph(s, panel.and_then(|p| p.icon.as_ref()), 16., t.foreground),
            ExplorerTab::Plugin {
                plugin_id: plugin.clone(),
                panel_id: panel_id.clone(),
                agent_id: Some(agent.clone()),
            },
        ));
        let opened = opened.clone();
        tabs.push_child(
            icon_button(
                format!("explorer-close-{key}"),
                &icons::X,
                tr(lang, "閉じる"),
                22.,
                14.,
                t.foreground_muted,
                t,
            )
            .on_press(move |s: &mut State| s.request_explorer_agent_tab_close(&opened)),
        );
    }
    if let ExplorerTab::Plugin {
        plugin_id,
        panel_id,
        agent_id,
    } = &current
    {
        let panel = s.plugin_panel(plugin_id, panel_id, agent_id.as_deref(), "explorer");
        body = body.scroll(ScrollSpec::default());
        if let Some(p) = panel
            && agent_id
                .as_deref()
                .is_none_or(|id| s.plugin_agent_available(id))
        {
            if let Some(error) = &p.error {
                body.push_child(
                    text(crate::plugin_view::panel_error(lang, error))
                        .color(t.status_danger)
                        .wrap(),
                );
            } else if let Some(tree) = &p.tree {
                let root = agent_id.as_ref().map_or_else(
                    || "explorer-root".to_owned(),
                    |id| format!("explorer-root-agent-{id}"),
                );
                body.push_child(crate::plugin_view::render_panel_tree(
                    s,
                    tree,
                    plugin_id,
                    &PluginPalette::new(t),
                    &root,
                ));
            }
        } else {
            body.push_child(text(tr(lang, "プラグインを利用できません")).color(t.foreground_muted));
        }
    }
    let panel = row()
        .key("explorer")
        .role("region")
        .label("Explorer")
        .h_full();
    let panel = if let Some(available) = available {
        let min_width = match &current {
            ExplorerTab::Plugin {
                plugin_id,
                panel_id,
                agent_id,
            } => s
                .plugin_panel(plugin_id, panel_id, agent_id.as_deref(), "explorer")
                .and_then(|panel| panel.min_width),
            _ => None,
        };
        panel
            .w(width(min_width, available))
            .child(el().key("explorer-divider").w(1.).h_full().fill(t.border))
    } else {
        panel.absolute(0., 0.).w_full().fill(t.surface0)
    };
    let body = if matches!(current, ExplorerTab::Plugin { .. }) {
        body.with_scroll_bar(t)
    } else {
        body
    };
    panel.child(
        col()
            .grow(1.)
            .min_w(0.)
            .h_full()
            .child(with_tab_wheel_scroll(
                tabs,
                "explorer-tab-scroll".into(),
                s,
                t,
            ))
            .child(body),
    )
}

/// Upstream `resolveExplorerSidebarWidth`: a panel may ask for more than the usual width, which
/// leaves the workspace at least 360px of the `available` ones.
fn width(min_width: Option<u32>, available: f32) -> f32 {
    let wanted = min_width.map_or(320., |width| (width as f32).max(320.));
    wanted.min((available - 360.).max(320.))
}

#[test]
fn a_panel_widens_the_explorer_without_crowding_the_workspace() {
    assert_eq!(width(None, 1000.), 320.);
    assert_eq!(width(Some(100), 1000.), 320.);
    assert_eq!(width(Some(500), 1000.), 500.);
    assert_eq!(width(Some(900), 1000.), 640.);
    assert_eq!(width(Some(900), 500.), 320.);
}

/// Why the last file operation failed.
pub(super) fn error_row(lang: Lang, error: &str, t: &Theme) -> El {
    row()
        .w_full()
        .px(8.)
        .center_y()
        .child(
            text(error.to_owned())
                .wrap()
                .shrink()
                .grow(1.)
                .color(t.status_danger),
        )
        .child(
            icon_button(
                "explorer-dismiss",
                &icons::X,
                tr(lang, "閉じる"),
                24.,
                14.,
                t.foreground,
                t,
            )
            .on_press(|s: &mut State| s.explorer_model_mut().error = None),
        )
}

/// Upstream `DiffModeMenu`.
pub(super) fn comparison_menu(
    s: &State,
    surface: ChangesSurface,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = s.settings.lang();
    let prefix = match surface {
        ChangesSurface::List => "changes",
        ChangesSurface::Diff => "working",
    };
    let current = s.diff_comparison();
    let open = s
        .explorer_model()
        .is_some_and(|m| m.comparison_open == Some(surface));
    let choices = [
        (CheckoutDiffMode::All, "すべての変更"),
        (CheckoutDiffMode::Uncommitted, "未コミット"),
        (CheckoutDiffMode::Base, "コミット済み"),
    ];
    let label = choices.iter().find(|(mode, _)| *mode == current);
    let trigger = row()
        .key(format!("{prefix}-diff-status-trigger"))
        .role("button")
        .label(tr(lang, "差分モード"))
        .focusable(true)
        .expanded(open)
        .center_y()
        .gap(4.)
        .px(6.)
        .py(4.)
        .radius(6.)
        .hover_fill(t.surface_hover)
        .children(label.map(|(_, label)| {
            text(tr(lang, label))
                .font(type_scale::base())
                .color(t.foreground_muted)
        }))
        .child(icon(&icons::CHEVRON_DOWN, 12.).color(t.foreground_extra_muted))
        .on_press(move |s: &mut State| {
            s.explorer_model_mut().comparison_open = (!open).then_some(surface);
        });
    let mut menu = Menu::new(format!("{prefix}-diff-status-menu"))
        .label(tr(lang, "差分モード"))
        .trigger(trigger)
        .open(open)
        .min_width(200.);
    for (mode, label) in choices {
        if mode == CheckoutDiffMode::All && !s.host_supports("checkoutDiffAll") {
            continue;
        }
        menu = menu.item(
            MenuItem::new(tr(lang, label))
                .key(format!("{prefix}-diff-mode-{mode:?}").to_lowercase())
                .checked(mode == current)
                .on_select(move |s: &mut State| s.select_diff_comparison(mode)),
        );
    }
    menu.on_close(|s: &mut State| s.explorer_model_mut().comparison_open = None)
        .build(kit, layer)
}

pub(super) fn discard_dialog(
    s: &State,
    surface: ChangesSurface,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) {
    let lang = s.settings.lang();
    let Some(PendingDiscard { path, .. }) = s
        .explorer_model()
        .and_then(|m| m.pending_discard.as_ref())
        .filter(|pending| pending.surface == surface)
    else {
        return;
    };
    let cancel = |s: &mut State| s.explorer_model_mut().pending_discard = None;
    Dialog::new("changes-discard", tr(lang, "変更を破棄しますか？"))
        .open(true)
        .width(440.)
        .fit()
        .child(
            text(trf(lang, "「{0}」への変更は完全に破棄されます。", &[path]))
                .wrap()
                .w_full()
                .color(t.foreground),
        )
        .footer(
            row()
                .gap(8.)
                .child(action_button(
                    "changes-discard-cancel",
                    tr(lang, "キャンセル"),
                    tr(lang, "キャンセル"),
                    true,
                    t.surface3,
                    t.foreground,
                    move |s, _| cancel(s),
                ))
                .child(action_button(
                    "changes-discard-confirm",
                    tr(lang, "破棄"),
                    tr(lang, "破棄"),
                    true,
                    t.destructive,
                    Color::WHITE,
                    |s, _| s.confirm_discard_changes(),
                )),
        )
        .on_close(cancel)
        .build(kit, layer);
}

/// Leads from an empty comparison to the one that has changes.
pub(super) fn other_comparison_link(s: &State, surface: ChangesSurface, t: &Theme) -> Option<El> {
    let lang = s.settings.lang();
    let mode = s.other_comparison()?;
    let label = if mode == CheckoutDiffMode::Base {
        tr(lang, "コミット済みの変更を表示")
    } else {
        tr(lang, "未コミットの変更を表示")
    };
    let key = match surface {
        ChangesSurface::List => "changes-other-comparison",
        ChangesSurface::Diff => "working-diff-other-comparison",
    };
    Some(
        row()
            .key(key)
            .role("button")
            .label(label)
            .focusable(true)
            .px(8.)
            .py(4.)
            .radius(6.)
            .hover_fill(t.surface_hover)
            .child(text(label).font(type_scale::base()).color(t.foreground))
            .on_press(move |s: &mut State| s.select_diff_comparison(mode)),
    )
}

fn changes(s: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>, overlay: bool) -> El {
    let lang = s.settings.lang();
    let mut list = col()
        .key("explorer-changes")
        .grow(1.)
        .min_h(0.)
        .w_full()
        .scroll(ScrollSpec::default());
    let too_large = s.explorer_model().is_some_and(|m| m.nothing_fits());
    if too_large {
        list.push_child(
            text(tr(lang, "この差分は大きすぎるためプレビューできません"))
                .px(8.)
                .font(type_scale::base())
                .color(t.foreground_muted)
                .wrap(),
        );
    }
    let mut link = None;
    let discard = s.can_discard_changes();
    let message = match s.explorer_model().and_then(|m| m.changes.as_ref()) {
        None => tr(lang, "変更を読み込み中..."),
        Some(Err(message)) => tr(lang, message),
        Some(Ok(files)) if files.is_empty() && !too_large => {
            link = other_comparison_link(s, ChangesSurface::List, t);
            tr(lang, "表示する変更はありません")
        }
        Some(Ok(files)) => {
            for file in files {
                list.push_child(change_row(lang, file, discard, t, overlay));
            }
            let target =
                s.explorer_model()
                    .and_then(|m| m.menu.as_ref())
                    .and_then(|(path, press)| {
                        let file = files.iter().find(|file| file.path == *path)?;
                        (discard || !file.is_deleted).then_some((file, *press))
                    });
            let mut menu =
                context_menu("changes-menu", list.with_scroll_bar(t), target.map(|v| v.1))
                    .label(tr(lang, "ファイル操作"));
            if let Some((file, _)) = target
                && !file.is_deleted
            {
                let path = file.path.clone();
                menu = menu.item(
                    MenuItem::new(tr(lang, "ファイルを開く").to_owned())
                        .key("changes-open-file")
                        .on_select_tx(move |s: &mut State, _| {
                            s.explorer_model_mut().menu = None;
                            s.open_explorer_target(&path, false, OpenSource::Diffs, overlay);
                        }),
                );
                if !overlay {
                    let path = file.path.clone();
                    menu = menu.item(
                        MenuItem::new(tr(lang, "横に開く").to_owned())
                            .key("changes-open-side")
                            .on_select_tx(move |s: &mut State, tx| {
                                s.explorer_model_mut().menu = None;
                                s.open_explorer_beside(&path, true);
                                tx.scroll_center(format!("working-diff-header-{path}"));
                            }),
                    );
                }
            }
            if let Some((file, _)) = target
                && discard
            {
                let pending = PendingDiscard {
                    surface: ChangesSurface::List,
                    path: file.path.clone(),
                    old_path: file.old_path.clone(),
                };
                menu = menu.item(
                    MenuItem::new(tr(lang, "変更を破棄").to_owned())
                        .key("changes-discard-file")
                        .on_select(move |s: &mut State| {
                            s.explorer_model_mut().menu = None;
                            s.request_discard(pending.clone());
                        }),
                );
            }
            return menu
                .on_close(|s: &mut State| s.explorer_model_mut().menu = None)
                .build(kit, layer)
                .shrink()
                .min_h(0.);
        }
    };
    list.child(
        text(message.to_owned())
            .px(8.)
            .font(type_scale::base())
            .color(t.foreground_muted)
            .wrap(),
    )
    .children(link)
    .with_scroll_bar(t)
}

fn change_row(
    lang: Lang,
    file: &paseo_protocol::checkout::ParsedDiffFile,
    discard: bool,
    t: &Theme,
    overlay: bool,
) -> El {
    let path = file.path.clone();
    let (folder, name) = path.rsplit_once('/').unwrap_or((ROOT, &path));
    let title = match &file.old_path {
        Some(old) => format!("{old} → {name}"),
        None => name.to_owned(),
    };
    let (status, color) = if file.is_deleted {
        (tr(lang, "削除"), t.status_danger)
    } else if file.is_new {
        (tr(lang, "新規"), t.status_success)
    } else {
        (tr(lang, "変更"), t.foreground_muted)
    };
    let item = row()
        .key(format!("explorer-change-{path}"))
        .label(format!("{path} {status}"))
        .w_full()
        .h(44.)
        .px(8.)
        .center_y()
        .gap(6.)
        .child(
            col()
                .grow(1.)
                .min_w(0.)
                .child(
                    text(title)
                        .font(type_scale::base())
                        .color(t.foreground)
                        .truncate(),
                )
                .child(
                    text(folder.to_owned())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .truncate(),
                ),
        )
        .child(text(status).font(type_scale::sm()).color(color))
        .child(
            text(format!("+{}", file.additions))
                .font(type_scale::sm())
                .color(t.status_success),
        )
        .child(
            text(format!("−{}", file.deletions))
                .font(type_scale::sm())
                .color(t.status_danger),
        );
    let item = if file.is_deleted && !discard {
        item
    } else {
        let target = path.clone();
        item.on_secondary_press(move |s: &mut State, p, _| {
            s.explorer_model_mut().menu = Some((target.clone(), p));
        })
    };
    item.role("button")
        .hover_fill(t.surface_hover)
        .on_press_tx(move |s: &mut State, tx| {
            s.open_explorer_target(&path, true, OpenSource::Diffs, overlay);
            tx.scroll_center(format!("working-diff-header-{path}"));
        })
}

fn toolbar(s: &State, m: &Model, t: &Theme) -> El {
    let lang = s.settings.lang();
    let label = match m.sort {
        Sort::Name => tr(lang, "名前"),
        Sort::Modified => tr(lang, "更新日時"),
        Sort::Size => tr(lang, "サイズ"),
    };
    let mut bar = row()
        .w_full()
        .h(36.)
        .px(8.)
        .center_y()
        .gap(4.)
        .child(
            row()
                .key("explorer-sort")
                .role("button")
                .label(label)
                .center_y()
                .px(6.)
                .h(28.)
                .radius(5.)
                .hover_fill(t.surface_hover)
                .child(
                    text(label)
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                )
                .gap(4.)
                .child(icon(&icons::CHEVRON_DOWN, 12.).color(t.foreground_muted))
                .on_press(State::explorer_cycle_sort),
        )
        .child(spacer());
    let button = |key: &'static str, glyph, label: &'static str| {
        icon_button(key, glyph, label, 28., 16., t.foreground_muted, t)
    };
    if s.explorer_can_edit() {
        bar.push_child(
            button("explorer-file", &icons::FILE_PLUS, tr(lang, "新規ファイル"))
                .on_press(|s: &mut State| s.explorer_begin_create(ROOT, Kind::File)),
        );
        bar.push_child(
            button(
                "explorer-folder",
                &icons::FOLDER_PLUS,
                tr(lang, "新規フォルダ"),
            )
            .on_press(|s: &mut State| s.explorer_begin_create(ROOT, Kind::Directory)),
        );
    }
    let (eye, hint) = if m.show_hidden {
        (&icons::EYE, tr(lang, "隠しファイルを非表示"))
    } else {
        (&icons::EYE_OFF, tr(lang, "隠しファイルを表示"))
    };
    bar.child(button("explorer-hidden", eye, hint).on_press(State::explorer_toggle_hidden))
        .child(
            button(
                "explorer-refresh",
                &icons::ROTATE_CW,
                tr(lang, "ファイルを更新"),
            )
            .on_press(State::explorer_refresh),
        )
}

fn search_field(m: &Model, t: &Theme, kit: &Kit) -> El {
    let mut field = row().w_full().px(8.).py(4.).center_y().gap(4.).child(
        TextInput::new(&m.search)
            .label("Search files")
            .placeholder("Search files")
            .width(None)
            .height(30.)
            .text_style(type_scale::base())
            .on_edit(|s: &mut State| &mut s.explorer_model_mut().search)
            .on_change(|s: &mut State, tx| {
                s.explorer_model_mut()
                    .search_changed(std::time::Instant::now());
                tx.wake_after(crate::explorer::SEARCH_DELAY);
            })
            .on_key(|s: &mut State, e, _| {
                if e.key != Key::Escape {
                    return false;
                }
                s.explorer_model_mut().clear_search();
                true
            })
            .build(kit)
            .key("explorer-search")
            .grow(1.)
            .shrink()
            .min_w(0.),
    );
    if !m.search.text.is_empty() {
        field.push_child(
            icon_button(
                "explorer-clear",
                &icons::X,
                "Clear search",
                24.,
                14.,
                t.foreground_muted,
                t,
            )
            .on_press(|s: &mut State| s.explorer_model_mut().clear_search()),
        );
    }
    field
}

fn tree(s: &State, m: &Model, t: &Theme, kit: &Kit, layer: &mut Vec<El>, overlay: bool) -> El {
    let lang = s.settings.lang();
    let mut list = col()
        .key("explorer-tree")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .scroll(ScrollSpec::default());
    let rows = visible_rows(m);
    if rows.is_empty() && m.filtering() {
        list.push_child(
            text(m.empty_search_message(lang).to_owned())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .wrap()
                .w_full()
                .px(12.)
                .py(8.),
        );
    } else if rows.is_empty() {
        let message = match m.listings.get(ROOT) {
            Some(Listing::Loaded(entries)) if entries.is_empty() => tr(lang, "ファイルなし"),
            Some(Listing::Loaded(_)) => tr(lang, "表示可能なファイルなし"),
            Some(Listing::Failed(msg)) => msg,
            _ => tr(lang, "ファイルを読み込み中..."),
        };
        list.push_child(
            text(message.to_owned())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .wrap()
                .w_full()
                .px(12.)
                .py(8.),
        );
        if matches!(m.listings.get(ROOT), Some(Listing::Failed(_))) {
            list.push_child(action_button(
                "explorer-retry",
                tr(lang, "再試行"),
                tr(lang, "再試行"),
                true,
                t.surface3,
                t.foreground,
                |s, _| s.explorer_refresh(),
            ));
        }
    }
    for item in rows {
        list.push_child(tree_row(lang, item, m, t, kit, overlay));
    }
    if s.explorer_can_edit() {
        list.push_child(el().w_full().grow(1.).min_h(24.).on_secondary_press(
            |s: &mut State, p, _| s.explorer_model_mut().menu = Some((ROOT.into(), p)),
        ));
    }
    let target = m
        .menu
        .as_ref()
        .filter(|(path, _)| path == ROOT || m.entry(path).is_some());
    let mut menu = context_menu(
        "explorer-menu",
        list.with_scroll_bar(t),
        target.map(|v| v.1),
    )
    .label(tr(lang, "ファイル操作"));
    if let Some((path, _)) = target {
        let kind = m.entry(path).map(|entry| &entry.kind);
        let directory = kind == Some(&Kind::Directory);
        let external = s.explorer_external_label(directory);
        for action in s.explorer_actions(kind, external.is_some()) {
            let (key, label, glyph) = match action {
                Action::File => ("file", tr(lang, "新規ファイル"), &icons::FILE_PLUS),
                Action::Folder => ("folder", tr(lang, "新規フォルダ"), &icons::FOLDER_PLUS),
                Action::Open => ("open", "Open file", &icons::FILE_TEXT),
                Action::Side => ("side", tr(lang, "横に開く"), &icons::PANEL_RIGHT),
                Action::DefaultApp => ("default-app", "Open in default app", &icons::EXTERNAL_LINK),
                Action::External => (
                    "external",
                    external.as_deref().unwrap_or_default(),
                    &icons::CODE_XML,
                ),
                Action::Download => ("download", "Download", &icons::DOWNLOAD),
                Action::AddToChat => ("add-to-chat", "Add to chat", &icons::MESSAGE_CIRCLE),
                Action::Copy => ("copy", tr(lang, "パスをコピー"), &icons::COPY),
                Action::Relative => ("relative", tr(lang, "相対パスをコピー"), &icons::COPY),
                Action::Rename => ("rename", tr(lang, "名前を変更"), &icons::PENCIL),
                Action::Duplicate => ("duplicate", tr(lang, "複製"), &icons::COPY),
                Action::Delete => ("delete", tr(lang, "削除"), &icons::TRASH_2),
            };
            let path = path.clone();
            let workspace = s.selected_workspace.clone();
            menu = menu.item(
                MenuItem::new(label.to_owned())
                    .key(format!("explorer-menu-{key}"))
                    .icon(glyph)
                    .on_select_tx(move |s: &mut State, tx| {
                        if workspace != s.selected_workspace {
                            return;
                        }
                        s.explorer_model_mut().menu = None;
                        match action {
                            Action::File => s.explorer_begin_create(&path, Kind::File),
                            Action::Folder => s.explorer_begin_create(&path, Kind::Directory),
                            Action::Open => {
                                if directory {
                                    s.explorer_press_row(&path);
                                } else {
                                    s.open_explorer_target(
                                        &path,
                                        false,
                                        OpenSource::ExplorerFiles,
                                        overlay,
                                    );
                                }
                            }
                            Action::Side => s.open_explorer_beside(&path, false),
                            Action::DefaultApp => s.explorer_open_default_app(&path),
                            Action::External => s.explorer_open_external(&path, directory),
                            Action::Download => s.explorer_download(&path),
                            Action::AddToChat => s.explorer_add_to_chat(&path),
                            Action::Copy | Action::Relative => {
                                tx.copy(s.explorer_copy_path(&path, action == Action::Relative))
                            }
                            Action::Rename => s.explorer_begin_rename(&path),
                            Action::Duplicate => s.explorer_duplicate(&path),
                            Action::Delete => s.explorer_request_delete(&path),
                        }
                    }),
            );
        }
    }
    // The menu's wrapper would grow with the rows, and the tree could not scroll.
    menu.on_close(|s: &mut State| s.explorer_model_mut().menu = None)
        .build(kit, layer)
        .shrink()
        .min_h(0.)
}

fn tree_row(lang: Lang, item: Row, m: &Model, t: &Theme, kit: &Kit, overlay: bool) -> El {
    if item.error {
        let path = item.path;
        return col()
            .w_full()
            .pl(12. + 16. * item.depth as f32)
            .child(
                text(item.name)
                    .font(type_scale::base())
                    .color(t.foreground_muted)
                    .wrap()
                    .w_full(),
            )
            .child(action_button(
                format!("explorer-retry-{path}"),
                tr(lang, "再試行"),
                tr(lang, "再試行"),
                true,
                t.surface3,
                t.foreground,
                move |s, _| s.ensure_directory(&path),
            ));
    }
    let dir = item.kind == Kind::Directory;
    let mut line = row()
        .key(format!("explorer-row-{}", item.path))
        .w_full()
        .h(30.)
        .pl(12. + 16. * item.depth as f32)
        .pr(8.)
        .gap(6.)
        .center_y()
        .hover_fill(t.surface_hover);
    if m.selected.as_ref() == Some(&item.path) {
        line = line.fill(t.surface_selected);
    }
    if m.reveal.as_ref() == Some(&item.path) {
        let key = format!("explorer-row-{}", item.path);
        // The mark mounts with the row, or on it when the row already shows.
        line.push_child(el().key("explorer-reveal").absolute(0., 0.).on_mount(
            move |s: &mut State, tx| {
                s.explorer_model_mut().reveal = None;
                tx.scroll_into_view(key.clone());
            },
        ));
    }
    let glyph = if dir {
        let chevron = if item.expanded {
            &icons::CHEVRON_DOWN
        } else {
            &icons::CHEVRON_RIGHT
        };
        line.push_child(icon(chevron, 16.).color(if item.loading {
            t.foreground_muted.alpha(0.4)
        } else {
            t.foreground_muted
        }));
        if item.expanded {
            &icons::FOLDER_OPEN
        } else {
            &icons::FOLDER
        }
    } else {
        line.push_child(el().w(16.));
        &icons::FILE
    };
    line.push_child(icon(glyph, 16.).color(t.foreground_muted));
    if item.editing {
        return line.child(
            TextInput::new(&m.input)
                .plain()
                .autofocus()
                .label(tr(lang, "名前"))
                .placeholder(if dir {
                    tr(lang, "フォルダ名")
                } else {
                    tr(lang, "ファイル名")
                })
                .width(None)
                .height(22.)
                .text_style(type_scale::base())
                .on_edit(|s: &mut State| &mut s.explorer_model_mut().input)
                .on_change(|s: &mut State, _| {
                    let text = s.explorer_model_mut().input.text.clone();
                    s.explorer_draft_edit(text);
                })
                .on_key(|s: &mut State, e, _| {
                    if e.key == Key::Escape {
                        s.explorer_draft_cancel();
                        true
                    } else {
                        false
                    }
                })
                .on_submit(|s: &mut State, tx| {
                    s.explorer_draft_submit();
                    tx.blur();
                })
                .on_blur(|s: &mut State, _| s.explorer_draft_submit())
                .build(kit)
                .key("explorer-draft")
                .grow(1.)
                .shrink()
                .min_w(0.)
                .border(1., t.border_focus)
                .radius(4.),
        );
    }
    let path = item.path.clone();
    let filtering = m.filtering();
    line = line.role("button").label(item.name.clone()).child(
        text(item.name)
            .font(type_scale::base())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    if filtering && let Some((directory, _)) = path.rsplit_once('/') {
        line.push_child(
            text(directory.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .truncate(),
        );
    }
    line.on_press_tx(move |s: &mut State, tx| {
        if dir {
            s.explorer_press_row(&path);
        } else {
            s.open_explorer_target(&path, false, OpenSource::ExplorerFiles, overlay);
        }
        if filtering && dir {
            tx.focus_when_shown(format!("explorer-row-{path}"), true);
        }
    })
    .on_secondary_press(move |s: &mut State, p, _| {
        s.explorer_model_mut().menu = Some((item.path.clone(), p))
    })
}
