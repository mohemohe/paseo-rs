//! The source panel for an open workspace file.
use crate::i18n::{Lang, tr, trf};
use crate::{
    State, code_keys, file_find,
    file_panels::{Preview, directory, preview_viewport_key},
    icons,
    plugin_view::{PluginPalette, panel_error, render_panel_tree},
    state::file_tab::{Conflict, EDITOR_PADDING, Model, source_viewport_key, wraps},
    theme::{Theme, metrics, type_scale},
    view::{
        ScrollBarExt, action_button,
        pane_find::{PaneFind, Replace},
        pane_key,
    },
    vim::Notice,
};
use rune::{
    Color, El, KeyEvent, ScrollSpec, SelectionStyle, Span, SurfaceFit, col, el, icon, row, text,
};
use rune_kit::{Kit, SegmentedControl, TextArea, TextAreaMetrics, syntax};
use std::{borrow::Cow, fmt::Write as _, ops::Range};

/// Padding beside the line numbers.
const GUTTER_PADDING: f32 = 10.;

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
    let preview = state.file_preview(path).filter(|_| file.loaded());
    if file.loaded() && file.image.is_none() {
        body.push_child(toolbar(
            state,
            path,
            file,
            preview.map(|(_, shown)| shown),
            t,
            kit,
            id,
        ));
    }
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
    let theme = crate::theme::preview_syntax(t, kit);
    let mut kit = kit.clone();
    kit.metrics.text_area = Some(TextAreaMetrics {
        style: type_scale::code(),
        padding: EDITOR_PADDING,
    });
    let key = (state.selected_workspace.clone(), path.to_owned());
    let find_key = key.clone();
    let read_only = file.locked();
    let mut edit = Cow::Borrowed(&file.edit);
    let vim = state.settings.vim_keybindings;
    let block = vim.then(|| file.vim.block(&file.edit)).flatten();
    if let Some(block) = &block {
        // Only what is drawn selects the character under the cursor.
        edit.to_mut().set_selection(block.end, block.start);
    }
    let viewport = file.viewport.get().unwrap_or_default();
    let line_count = file.extent().1;
    let digits = "0".repeat(line_count.to_string().len().max(2));
    let gutter = rune::text::advance(&digits, type_scale::code()) + 2. * GUTTER_PADDING + 1.;
    let pane = (viewport.right - viewport.left - gutter).max(0.);
    // Before the first layout, prose takes all there is.
    let width = if wraps(path) {
        (pane > 0.).then_some(pane)
    } else {
        Some(file.width().max(pane))
    };
    let edited = key.clone();
    let typed = key.clone();
    let mut input = TextArea::new(&edit)
        .plain()
        .label(path.to_owned())
        .width(width)
        .rows(viewport.rows())
        .spellcheck(false)
        .line_home_end(true)
        .return_inserts_newline(true)
        .read_only(read_only)
        .on_edit(move |s: &mut State| &mut s.files.get_mut(&key).expect("open file").edit)
        .on_change(move |s: &mut State, tx| s.file_typed(&edited, tx))
        .on_key(move |s: &mut State, event: &KeyEvent, tx| {
            let Some(file) = s.files.get_mut(&typed) else {
                return false;
            };
            let mut indents = !read_only;
            let language = code_keys::language(&typed.1);
            if vim {
                file.vim.language = language;
                let lines = file.visible_lines();
                let outcome = file
                    .vim
                    .key(&mut s.vim, &mut file.edit, event, read_only, lines);
                if s.finish_vim(&typed, outcome, tx) {
                    return true;
                }
                indents &= s.files[&typed].vim.inserts();
            }
            let Some(file) = s.files.get_mut(&typed).filter(|_| indents) else {
                return false;
            };
            let Some(after) = code_keys::indent(&mut file.edit, language, event, vim) else {
                return false;
            };
            if vim {
                file.vim.indented(&file.edit, after);
            }
            s.file_typed(&typed, tx);
            true
        });
    let painted = file.painted(path);
    let language = code_keys::language(path);
    let colours = syntax::highlight(language, &file.edit.text);
    let first = colours.partition_point(|(range, _)| range.end <= painted.start);
    let last = colours.partition_point(|(range, _)| range.start < painted.end);
    let mut spans = theme.spans(&colours[first..last.max(first)], 0);
    let shows = |range: &Range<usize>| range.end > painted.start && range.start < painted.end;
    let caret = block.as_ref().map_or(file.edit.focus, |block| block.start);
    // The bracket before the caret comes first, but the cursor of Vim is on one.
    let near = [
        caret.checked_sub(1).filter(|_| block.is_none()),
        Some(caret),
    ];
    let near = near.into_iter().flatten();
    let brackets = near
        .filter(|_| file.edit.anchor == file.edit.focus)
        .find_map(|at| code_keys::brackets(&file.edit.text, language, at));
    if let Some((open, close)) = brackets {
        let color = t.accent.alpha(0.3);
        spans.extend([open, close].map(|at| Span::new(at, at + 1).bg(color, 0.)));
    }
    if vim {
        let key = (state.selected_workspace.clone(), path.to_owned());
        input = input.on_input_paste(move |s: &mut State, content, _| {
            let file = s.files.get_mut(&key);
            file.is_some_and(|file| file.vim.paste(&mut s.vim, &mut file.edit, content.text()))
        });
        let mark = |found: Range<usize>| {
            Span::new(found.start, found.end).bg(t.status_warning.alpha(0.35), 0.)
        };
        let found = file.vim.matches(&state.vim, &file.edit.text);
        spans.extend(found.into_iter().filter(shows).map(mark));
    }
    if state.file_find.open_for(&find_key) {
        let (start, end) = file.edit.range();
        let mark = |found: Range<usize>| {
            let selected = found == (start..end);
            let alpha = if selected { 0.45 } else { 0.18 };
            Span::new(found.start, found.end).bg(t.accent.alpha(alpha), 0.)
        };
        let found = state.file_find.matches(&file.edit.text);
        spans.extend(found.into_iter().filter(shows).map(mark));
    }
    if block.is_some() {
        let cursor = SelectionStyle::new(t.foreground)
            .ink(t.surface0)
            .inactive(t.surface4, None);
        input = input.selection_style(cursor);
    }
    let scrolled = file.viewport.clone();
    let step = move |y: Option<f32>| {
        let viewport = scrolled.get().unwrap_or_default();
        viewport.step(y.map_or(viewport.offset, |y| viewport.top - y))
    };
    let shown = step(None);
    let prose = width.filter(|_| wraps(path));
    let rows = prose.map(|width| file.wrapped_rows(width - 2. * EDITOR_PADDING));
    let active = file.edit.line_of_byte(caret);
    let numbers = line_numbers(line_count, rows.as_deref(), active, t).w(gutter);
    let mut code = col().key("file-code").grow(1.).shrink().min_w(0.);
    if !wraps(path) {
        code = code.scroll_x();
    }
    let input = row()
        .key(pane_key(id, "file-editor"))
        .w_full()
        .child(numbers)
        .child(code.child(input.spans(spans).build(&kit)))
        .on_layout_tx(move |_: &mut State, rect: [f32; 4], tx| {
            // What is painted follows the scrolling.
            if step(Some(rect[1])) == shown {
                tx.live_only();
            }
        });
    let viewport = file.viewport.clone();
    let layout_viewport = file.viewport.clone();
    let key = source_viewport_key(&state.selected_workspace, path);
    let offset = file.source_offset.clone();
    // Rune forgets where a viewport was once it is hidden. A line link scrolls it itself.
    let left = (!file.scrolls_to_line()).then(|| (key.clone(), offset.get()));
    let source = col()
        .key(key)
        .on_mount(move |_: &mut State, tx| {
            if let Some((key, offset)) = left.clone() {
                tx.scroll_to_y(key, offset);
            }
        })
        .grow(1.)
        .shrink()
        .min_h(0.)
        .w_full()
        .scroll(ScrollSpec::default())
        .on_layout_tx(move |_: &mut State, rect: [f32; 4], tx| {
            let mut current = layout_viewport.get().unwrap_or_default();
            let size = (current.rows(), current.right - current.left);
            current.top = rect[1];
            current.height = rect[3];
            current.left = rect[0];
            current.right = rect[0] + rect[2];
            layout_viewport.set(Some(current));
            // The editor fills it.
            if (current.rows(), rect[2]) == size {
                tx.live_only();
            }
        })
        .on_scroll_offset(move |pos| {
            let mut current = viewport.get().unwrap_or_default();
            current.offset = pos.offset[1];
            offset.set(pos.offset[1]);
            current.height = pos.viewport[1];
            viewport.set(Some(current));
        })
        .child(input)
        .with_scroll_bar(t);
    // The widget floats over the source.
    let mut over = col().grow(1.).shrink().min_h(0.).w_full().child(source);
    let active = pane_key(id, "file-editor/file-code/input") == state.file_editor_key();
    if active && state.file_find.open_for(&find_key) {
        over.push_child(find_panel(state, file, lang, t));
    }
    body.child(over)
}

/// The number of each line, at the first of the rows it takes.
fn line_numbers(count: usize, rows: Option<&[usize]>, active: usize, t: &Theme) -> El {
    let digits = count.to_string().len().max(2);
    let mut numbers = String::with_capacity(count * (digits + 1));
    let mut shown = 0..0;
    for line in 0..count {
        if line > 0 {
            let rows = rows.and_then(|rows| rows.get(line - 1));
            numbers.extend(std::iter::repeat_n('\n', rows.copied().unwrap_or(1)));
        }
        let start = numbers.len();
        let _ = write!(numbers, "{:>digits$}", line + 1);
        if line == active {
            shown = start..numbers.len();
        }
    }
    col()
        .key("file-lines")
        .self_stretch()
        .py(EDITOR_PADDING)
        .px(GUTTER_PADDING)
        .border_sides([0., 1., 0., 0.], t.border)
        .a11y_hidden()
        .child(
            text(numbers)
                .font(type_scale::code())
                .color(t.foreground_muted)
                .spans(vec![Span::new(shown.start, shown.end).color(t.foreground)]),
        )
}

fn find_panel(state: &State, file: &Model, lang: Lang, t: &Theme) -> El {
    let find = &state.file_find;
    let inset = Some(file_find::INSET);
    let (top, bottom) = if find.bottom {
        (None, inset)
    } else {
        (inset, None)
    };
    PaneFind {
        key: file_find::KEY,
        placeholder: tr(lang, "ペイン内を検索"),
        input: &find.input,
        edit: |state| &mut state.file_find.input,
        changed: State::file_find_changed,
        status: find.status(&file.edit, lang),
        can_navigate: !find.matches(&file.edit.text).is_empty(),
        step: State::step_file_find,
        close: State::close_file_find,
        replace: (!file.locked()).then_some(Replace {
            expanded: find.replaces,
            toggle: State::toggle_file_replace,
            input: &find.replacement,
            edit: |state| &mut state.file_find.replacement,
            run: State::replace_in_file,
        }),
    }
    .build(lang, t)
    .pin(None, top, inset, bottom)
}

/// The file's size and lines, whether it is saved, the caret, and the switch between the preview and
/// the source (upstream `TextFileToolbar`).
fn toolbar(
    state: &State,
    path: &str,
    file: &Model,
    preview: Option<bool>,
    t: &Theme,
    kit: &Kit,
    id: Option<u64>,
) -> El {
    let lang = state.settings.lang();
    let faint = |value: String, label: String| {
        text(value)
            .label(label)
            .font(type_scale::sm())
            .color(t.foreground_extra_muted)
    };
    let (size, lines) = file.extent();
    let size = crate::composer::format_bytes(size);
    let lines = trf(lang, "{0} 行", &[&lines.to_string()]);
    let about = trf(lang, "ファイルサイズ {0}", &[&size]);
    let mut toolbar = row()
        .key(pane_key(id, "file-toolbar"))
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .px(12.)
        .center_y()
        .gap(12.)
        .border_sides([0., 0., 1., 0.], t.border)
        .child(
            row()
                .grow(1.)
                .shrink()
                .min_w(0.)
                .clip_rounded(0.)
                .center_y()
                .gap(8.)
                .child(faint(size, about))
                .child(faint(lines.clone(), lines)),
        );
    let muted = |value: &str| text(value).font(type_scale::sm()).color(t.foreground_muted);
    if file.read_only() {
        toolbar.push_child(muted(tr(lang, "読み取り専用")));
    } else if file.saving() {
        toolbar.push_child(muted(tr(lang, "保存中...")));
    } else if file.save_failed() {
        toolbar.push_child(muted(tr(lang, "保存に失敗しました")).color(t.status_danger));
    } else if file.dirty() {
        toolbar.push_child(
            el().size(6., 6.)
                .radius(3.)
                .fill(t.foreground_extra_muted)
                .role("img")
                .label(tr(lang, "未保存の変更")),
        );
    }
    if preview != Some(true) {
        let mut caret = file.edit.focus;
        if state.settings.vim_keybindings {
            caret = file.vim.caret(&file.edit);
            if let Some(prompt) = file.vim.prompt() {
                toolbar.push_child(muted(prompt).key(pane_key(id, "file-vim-search")));
            } else if let Some(notice) = file.vim.notice() {
                let asks = matches!(notice, Notice::Replace(_));
                let notice = match notice {
                    Notice::Replace(with) => {
                        trf(lang, "「{0}」に置き換えますか? (y/n/a/q/l)", &[with])
                    }
                    Notice::NotFound(pattern) => trf(lang, "見つかりません: {0}", &[pattern]),
                    Notice::Unknown(line) => trf(lang, "実行できないコマンド: {0}", &[line]),
                };
                let color = if asks {
                    t.foreground_muted
                } else {
                    t.status_danger
                };
                let notice = muted(&notice).color(color);
                let notice = notice.shrink().min_w(0.).truncate();
                toolbar.push_child(notice.key(pane_key(id, "file-vim-notice")));
            }
            if let Some(name) = state.vim.recording() {
                let recording = trf(lang, "記録中 @{0}", &[&name.to_string()]);
                toolbar.push_child(muted(&recording).key(pane_key(id, "file-vim-recording")));
            }
            let mode = file.vim.mode(&file.edit);
            let label = trf(lang, "Vim モード {0}", &[mode]);
            toolbar.push_child(faint(mode.to_owned(), label).key(pane_key(id, "file-vim-mode")));
        }
        let (line, column) = file.position(caret);
        let (line, column) = (line.to_string(), column.to_string());
        let label = trf(lang, "{0} 行、{1} 列", &[&line, &column]);
        toolbar.push_child(faint(format!("Ln {line}, Col {column}"), label));
    }
    if let Some(shown) = preview {
        let path = path.to_owned();
        let labels = [tr(lang, "プレビュー"), tr(lang, "ソース")];
        toolbar.push_child(
            SegmentedControl::new(&labels, Some(usize::from(!shown)))
                .fit()
                .label(tr(lang, "表示"))
                .on_pick(move |s: &mut State, index, _| s.show_file_source(&path, index == 1))
                .build(kit)
                .key(pane_key(id, "file-preview-mode")),
        );
    }
    toolbar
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
    let key = preview_viewport_key(workspace, path);
    let offset = file.panel.preview_offset.clone();
    let (scrolled, left) = (key.clone(), offset.get());
    col()
        .key(key)
        .on_mount(move |_: &mut State, tx| tx.scroll_to_y(scrolled.clone(), left))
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
