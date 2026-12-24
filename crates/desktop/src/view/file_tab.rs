//! The source panel for an open workspace file.
use crate::i18n::{Lang, tr};
use crate::{
    State,
    file_panels::{Preview, directory, preview_viewport_key},
    icons,
    plugin_view::{PluginPalette, panel_error, render_panel_tree},
    state::file_tab::{Conflict, EDITOR_PADDING, Model, source_viewport_key},
    theme::{Theme, metrics, type_scale},
    view::{ScrollBarExt, action_button, pane_key},
};
use rune::{Color, El, ScrollSpec, SurfaceFit, col, el, icon, row, text};
use rune_kit::{Kit, SegmentedControl, TextArea, TextAreaMetrics};

pub(super) fn panel(state: &State, path: &str, t: &Theme, kit: &Kit, id: Option<u64>) -> El {
    let lang = state.settings.lang();
    let mut body = col()
        .key(pane_key(id, "file-panel"))
        .grow(1.)
        .shrink()
        .min_h(0.)
        .w_full();
    let Some(file) = state.file_tab(path) else {
        return body;
    };
    if let Some((plugin_id, tree)) = state.plugin_file_view(path) {
        return body.child(match tree {
            Some(Ok(tree)) => render_panel_tree(
                state,
                tree,
                plugin_id,
                &PluginPalette::new(t),
                &pane_key(id, "file-panel-plugin"),
            ),
            Some(Err(error)) => text(panel_error(lang, error))
                .padding(16.)
                .font(type_scale::base())
                .color(t.status_danger)
                .wrap(),
            None => text(tr(lang, "読み込み中..."))
                .padding(16.)
                .font(type_scale::base())
                .color(t.foreground_muted),
        });
    }
    let mut toolbar = row()
        .w_full()
        .px(12.)
        .py(6.)
        .center_y()
        .gap(10.)
        .border_sides([0., 0., 1., 0.], t.border)
        .child(
            text(path.to_owned())
                .font(type_scale::code())
                .color(t.foreground_muted)
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate()
                .help(path.to_owned()),
        );
    if file.read_only() {
        toolbar.push_child(
            text(tr(lang, "読み取り専用"))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    } else if file.loaded() {
        if file.saving() {
            toolbar.push_child(
                text(tr(lang, "保存中..."))
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            );
        } else if file.dirty() {
            toolbar.push_child(
                text("●")
                    .label(tr(lang, "未保存の変更"))
                    .color(t.status_warning),
            );
        }
        toolbar.push_child(action_button(
            pane_key(id, "file-save"),
            tr(lang, "保存"),
            tr(lang, "保存"),
            state.is_connected() && file.can_save(false),
            t.surface3,
            t.foreground,
            |s, _| s.save_file(false),
        ));
    }
    let preview = state.file_preview(path).filter(|_| file.loaded());
    if let Some((_, shown)) = preview {
        let path = path.to_owned();
        let labels = [tr(lang, "プレビュー"), tr(lang, "ソース")];
        toolbar.push_child(
            SegmentedControl::new(&labels, Some(usize::from(!shown)))
                .fit()
                .label(tr(lang, "表示"))
                .on_pick(move |s: &mut State, index, tx| s.show_file_source(&path, index == 1, tx))
                .build(kit)
                .key(pane_key(id, "file-preview-mode")),
        );
    }
    body.push_child(toolbar);
    if let Some(conflict) = &file.conflict {
        body.push_child(alert(lang, file, conflict, state.is_connected(), t, id));
    }
    if let Some(message) = &file.notice {
        body.push_child(
            text(message.clone())
                .padding(16.)
                .font(type_scale::base())
                .color(t.foreground_muted)
                .wrap(),
        );
    }
    if let Some(image) = &file.image {
        if image.image.size().is_some() {
            body.push_child(
                el().key(pane_key(id, "file-image"))
                    .grow(1.)
                    .shrink()
                    .min_h(0.)
                    .w_full()
                    .pixels_fit(image.image.pixels(), SurfaceFit::Fit),
            );
        } else if file.notice.is_none() {
            body.push_child(
                text(tr(lang, "読み込み中..."))
                    .padding(16.)
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            );
        }
        return body;
    }
    if !file.loaded() {
        if file.notice.is_none() && file.conflict.is_none() {
            body.push_child(
                text(tr(lang, "読み込み中..."))
                    .padding(16.)
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            );
        }
        return body;
    }
    match preview {
        Some((Preview::Markdown, true)) => return body.child(markdown(state, path, file, t)),
        Some((Preview::Html, true)) => {
            let page = crate::document_frame::page(state, file.panel.tab_id(), &file.edit.text);
            let page = page.grow(1.).shrink().min_h(0.).w_full();
            return body.child(page.fill(Color::WHITE));
        }
        _ => {}
    }
    let mut kit = kit.clone();
    kit.metrics.text_area = Some(TextAreaMetrics {
        style: type_scale::code(),
        padding: EDITOR_PADDING,
    });
    let key = (state.selected_workspace.clone(), path.to_owned());
    let input = TextArea::new(&file.edit)
        .plain()
        .label(path.to_owned())
        .width(None)
        .spellcheck(false)
        .return_inserts_newline(true)
        .read_only(file.reloading || file.read_only())
        .on_edit(move |s: &mut State| &mut s.files.get_mut(&key).expect("open file").edit)
        .on_change(|s: &mut State, _| {
            s.publish_unsaved();
        })
        .build(&kit)
        .key(pane_key(id, "file-editor"));
    let viewport = file.viewport.clone();
    let layout_viewport = file.viewport.clone();
    body.child(
        col()
            .key(source_viewport_key(&state.selected_workspace, path))
            .grow(1.)
            .shrink()
            .min_h(0.)
            .w_full()
            .scroll(ScrollSpec::default())
            .on_layout_tx(move |_: &mut State, rect: [f32; 4], tx| {
                let mut current = layout_viewport.get().unwrap_or_default();
                current.top = rect[1];
                current.height = rect[3];
                layout_viewport.set(Some(current));
                tx.live_only();
            })
            .on_scroll_offset(move |pos| {
                let mut current = viewport.get().unwrap_or_default();
                current.offset = pos.offset[1];
                current.height = pos.viewport[1];
                viewport.set(Some(current));
            })
            .child(input)
            .with_scroll_bar(t),
    )
}

/// The rendered file, in the column a chat has.
fn markdown(state: &State, path: &str, file: &Model, t: &Theme) -> El {
    let workspace = &state.selected_workspace;
    let key = format!("markdown-{workspace}-{path}");
    let document = super::session::document(state, key, &file.edit.text, &directory(file), t);
    let mut frame = col().w_full().self_center().px(8.).child(document);
    if let Some(width) = metrics::content_max_width() {
        frame = frame.max_w(width);
    }
    let offset = file.panel.preview_offset.clone();
    col()
        .key(preview_viewport_key(workspace, path))
        .grow(1.)
        .shrink()
        .min_h(0.)
        .w_full()
        .scroll(ScrollSpec::default())
        .on_scroll_offset(move |pos| offset.set(pos.offset[1]))
        .child(col().w_full().px(16.).py(16.).child(frame))
        .with_scroll_bar(t)
}

fn alert(
    lang: Lang,
    file: &Model,
    conflict: &Conflict,
    connected: bool,
    t: &Theme,
    id: Option<u64>,
) -> El {
    let (title, description) = match conflict {
        Conflict::Deleted => (
            tr(lang, "ファイルはディスク上から削除されました"),
            Some(tr(lang, "開いているコピーは保持されています。")),
        ),
        Conflict::Changed(stamp) => (
            tr(lang, "ディスク上で変更されました"),
            stamp.as_ref().map(|_| {
                tr(
                    lang,
                    "ローカルの内容は保持されています。残すバージョンを選択してください。",
                )
            }),
        ),
    };
    let mut message = col().grow(1.).shrink().min_w(0.).gap(4.).child(
        text(title)
            .font(type_scale::base_medium())
            .color(t.status_warning)
            .wrap(),
    );
    if let Some(description) = description {
        message.push_child(
            text(description)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .wrap(),
        );
    }
    let mut alert = row()
        .key(pane_key(id, "file-conflict-alert"))
        .role("alert")
        .label(title)
        .w_full()
        .center_y()
        .px(12.)
        .py(8.)
        .gap(8.)
        .fill(t.surface1)
        .border_sides([0., 0., 1., 0.], t.status_warning)
        .child(icon(&icons::TRIANGLE_ALERT, 16.).color(t.status_warning))
        .child(message);
    if let Conflict::Changed(stamp) = conflict {
        if stamp.is_some() {
            alert.push_child(action_button(
                pane_key(id, "file-overwrite"),
                tr(lang, "上書き"),
                tr(lang, "上書き"),
                connected && file.can_save(true),
                t.surface3,
                t.foreground,
                |s, _| s.save_file(true),
            ));
        }
        alert.push_child(action_button(
            pane_key(id, "file-reload"),
            tr(lang, "再読み込み"),
            tr(lang, "再読み込み"),
            connected && !file.saving() && !file.reloading,
            t.surface3,
            t.foreground,
            |s, _| s.reload_file(),
        ));
    }
    alert
}
