//! Workspace explorer and its native Files tab.
use super::{action_button, icon_button};
use crate::{
    State,
    explorer::{ExplorerTab, Kind, Listing, Model, ROOT, Row, Sort, visible_rows},
    icons,
    plugin_view::PluginPalette,
    theme::{Theme, type_scale},
};
use rune::{Color, El, Key, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{Dialog, Kit, MenuItem, TextInput, context_menu};

pub(super) fn panel(s: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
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
        .h(36.)
        .w_full()
        .px(4.)
        .center_y()
        .scroll_x()
        .child(tab(
            "explorer-tab-files".into(),
            "ファイル".into(),
            icon(&icons::FOLDER, 16.).color(t.foreground),
            ExplorerTab::Files,
        ));
    let mut body = col().grow(1.).min_h(0.).w_full();
    if current == ExplorerTab::Files {
        let empty = Model::default();
        let model = s.explorer_model().unwrap_or(&empty);
        body = body.child(toolbar(s, model, t));
        if let Some(error) = &model.error {
            body = body.child(
                row()
                    .w_full()
                    .px(8.)
                    .center_y()
                    .child(
                        text(error.clone())
                            .wrap()
                            .shrink()
                            .grow(1.)
                            .color(t.status_danger),
                    )
                    .child(
                        icon_button(
                            "explorer-dismiss",
                            &icons::X,
                            "閉じる",
                            24.,
                            14.,
                            t.foreground,
                            t,
                        )
                        .on_press(|s: &mut State| s.explorer_model_mut().error = None),
                    ),
            );
        }
        body = body.child(tree(s, model, t, kit, layer));
        if let Some(path) = &model.pending_delete
            && let Some(entry) = model.entry(path)
        {
            let title = if entry.kind == Kind::Directory {
                "フォルダを削除しますか？"
            } else {
                "ファイルを削除しますか？"
            };
            Dialog::new("explorer-delete", title)
                .open(true)
                .width(440.)
                .fit()
                .child(
                    text(format!("「{}」は完全に削除されます。", entry.name))
                        .wrap()
                        .w_full()
                        .color(t.foreground),
                )
                .footer(
                    row()
                        .gap(8.)
                        .child(action_button(
                            "explorer-cancel",
                            "キャンセル",
                            "キャンセル",
                            true,
                            t.surface3,
                            t.foreground,
                            |s, _| s.explorer_cancel_delete(),
                        ))
                        .child(action_button(
                            "explorer-confirm",
                            "削除",
                            "削除",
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
    for p in s.explorer_plugin_panels() {
        let id = ExplorerTab::Plugin {
            plugin_id: p.plugin_id.clone(),
            panel_id: p.panel_id.clone(),
        };
        if current == id {
            body = body.scroll(ScrollSpec::default());
            if let Some(error) = &p.error {
                body.push_child(text(error.clone()).color(t.status_danger).wrap());
            } else if let Some(tree) = &p.tree {
                body.push_child(crate::plugin_view::render_panel_tree(
                    tree,
                    &p.plugin_id,
                    &PluginPalette::new(t),
                    "explorer-root",
                ));
            }
        }
        tabs.push_child(tab(
            format!("explorer-tab-{}-{}", p.plugin_id, p.panel_id),
            p.title.clone(),
            crate::plugin_icons::glyph(s, p.icon.as_ref(), 16., t.foreground),
            id,
        ));
    }
    row()
        .key("explorer")
        .role("region")
        .label("Explorer")
        .w(320.)
        .h_full()
        .child(el().w(1.).h_full().fill(t.border))
        .child(col().grow(1.).min_w(0.).h_full().child(tabs).child(body))
}

fn toolbar(s: &State, m: &Model, t: &Theme) -> El {
    let label = match m.sort {
        Sort::Name => "名前",
        Sort::Modified => "更新日時",
        Sort::Size => "サイズ",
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
            button("explorer-file", &icons::FILE_PLUS, "新規ファイル")
                .on_press(|s: &mut State| s.explorer_begin_create(ROOT, Kind::File)),
        );
        bar.push_child(
            button("explorer-folder", &icons::FOLDER_PLUS, "新規フォルダ")
                .on_press(|s: &mut State| s.explorer_begin_create(ROOT, Kind::Directory)),
        );
    }
    let (eye, hint) = if m.show_hidden {
        (&icons::EYE, "隠しファイルを非表示")
    } else {
        (&icons::EYE_OFF, "隠しファイルを表示")
    };
    bar.child(button("explorer-hidden", eye, hint).on_press(State::explorer_toggle_hidden))
        .child(
            button("explorer-refresh", &icons::ROTATE_CW, "ファイルを更新")
                .on_press(State::explorer_refresh),
        )
}

fn tree(s: &State, m: &Model, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let mut list = col()
        .key("explorer-tree")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .scroll(ScrollSpec::default());
    let rows = visible_rows(m);
    if rows.is_empty() {
        let message = match m.listings.get(ROOT) {
            Some(Listing::Loaded(entries)) if entries.is_empty() => "ファイルなし",
            Some(Listing::Loaded(_)) => "表示可能なファイルなし",
            Some(Listing::Failed(msg)) => msg,
            _ => "ファイルを読み込み中...",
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
                "再試行",
                "再試行",
                true,
                t.surface3,
                t.foreground,
                |s, _| s.explorer_refresh(),
            ));
        }
    }
    for item in rows {
        list.push_child(tree_row(item, m, t, kit));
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
    let mut menu = context_menu("explorer-menu", list, target.map(|v| v.1)).label("ファイル操作");
    if let Some((path, _)) = target {
        for action in actions(
            path == ROOT,
            s.explorer_can_edit(),
            s.explorer_can_duplicate(),
        ) {
            let (key, label, glyph) = match action {
                Action::File => ("file", "新規ファイル", &icons::FILE_PLUS),
                Action::Folder => ("folder", "新規フォルダ", &icons::FOLDER_PLUS),
                Action::Copy => ("copy", "パスをコピー", &icons::COPY),
                Action::Relative => ("relative", "相対パスをコピー", &icons::COPY),
                Action::Rename => ("rename", "名前を変更", &icons::PENCIL),
                Action::Duplicate => ("duplicate", "複製", &icons::COPY),
                Action::Delete => ("delete", "削除", &icons::TRASH_2),
            };
            let path = path.clone();
            let workspace = s.selected_workspace.clone();
            menu = menu.item(
                MenuItem::new(label)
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
    menu.on_close(|s: &mut State| s.explorer_model_mut().menu = None)
        .build(kit, layer)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    File,
    Folder,
    Copy,
    Relative,
    Rename,
    Duplicate,
    Delete,
}
fn actions(root: bool, edit: bool, duplicate: bool) -> Vec<Action> {
    use Action::*;
    let mut items = vec![];
    if edit {
        items.extend([File, Folder]);
    }
    if !root {
        items.extend([Copy, Relative]);
        if edit {
            items.push(Rename);
        }
        if duplicate {
            items.push(Duplicate);
        }
        if edit {
            items.push(Delete);
        }
    }
    items
}

fn tree_row(item: Row, m: &Model, t: &Theme, kit: &Kit) -> El {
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
                "再試行",
                "再試行",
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
                .label("名前")
                .placeholder(if dir {
                    "フォルダ名"
                } else {
                    "ファイル名"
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
    line.role("button")
        .label(item.name.clone())
        .child(
            text(item.name)
                .font(type_scale::base())
                .color(t.foreground)
                .shrink()
                .truncate(),
        )
        .on_press(move |s: &mut State| s.explorer_press_row(&path))
        .on_secondary_press(move |s: &mut State, p, _| {
            s.explorer_model_mut().menu = Some((item.path.clone(), p))
        })
}

#[test]
fn explorer_menu_capabilities() {
    use Action::*;
    assert_eq!(actions(true, true, true), [File, Folder]);
    assert!(actions(true, false, true).is_empty());
    assert_eq!(actions(false, false, false), [Copy, Relative]);
    assert_eq!(actions(false, false, true), [Copy, Relative, Duplicate]);
    assert_eq!(
        actions(false, true, false),
        [File, Folder, Copy, Relative, Rename, Delete]
    );
    assert_eq!(
        actions(false, true, true),
        [File, Folder, Copy, Relative, Rename, Duplicate, Delete]
    );
}
