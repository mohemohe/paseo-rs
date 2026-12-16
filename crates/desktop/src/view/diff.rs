//! Unified working-tree diff shared with the Changes list.
use crate::{
    State, icons,
    i18n::{Lang, tr},
    theme::{Theme, type_scale},
};
use paseo_protocol::checkout::{DiffFileStatus, DiffHunk, DiffLineType, ParsedDiffFile};
use rune::{El, ScrollSpec, col, icon, row, text};

pub(super) fn panel(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut document = col()
        .key(format!("working-diff-{}", state.selected_workspace))
        .grow(1.)
        .shrink()
        .min_h(0.)
        .w_full()
        .scroll(ScrollSpec::default());
    let Some(model) = state.explorer_model() else {
        return document.child(message(tr(lang, "変更を読み込み中..."), t));
    };
    if model.diff_too_large {
        document.push_child(message(
            tr(lang, "この差分は大きすぎるためプレビューできません"),
            t,
        ));
    }
    let files = match &model.changes {
        None => return document.child(message(tr(lang, "変更を読み込み中..."), t)),
        Some(Err(error)) => return document.child(message(tr(lang, error), t)),
        Some(Ok(files)) => files,
    };
    if files.is_empty() && !model.diff_too_large {
        return document.child(message(tr(lang, "表示する変更はありません"), t));
    }
    for file in files {
        let collapsed = model.collapsed_diffs.contains(&file.path);
        document.push_child(header(lang, file, collapsed, t));
        if collapsed {
            continue;
        }
        match file.status {
            Some(DiffFileStatus::Binary) => {
                document.push_child(message(tr(lang, "バイナリファイル"), t));
            }
            Some(DiffFileStatus::TooLarge) => {
                document.push_child(message(
                    tr(lang, "差分が大きすぎて表示できません"),
                    t,
                ));
            }
            Some(DiffFileStatus::Ok) | None => {
                for hunk in &file.hunks {
                    append_hunk(&mut document, hunk, t);
                }
            }
        }
    }
    document
}

fn message(label: &str, t: &Theme) -> El {
    text(label.to_owned())
        .padding(16.)
        .font(type_scale::base())
        .color(t.foreground_muted)
        .wrap()
}

fn header(lang: Lang, file: &ParsedDiffFile, collapsed: bool, t: &Theme) -> El {
    let path = file.path.clone();
    let title = match &file.old_path {
        Some(old) => format!("{old} → {path}"),
        None => path.clone(),
    };
    let (status, color) = if file.is_deleted {
        (tr(lang, "削除"), t.diff_deletion)
    } else if file.is_new {
        (tr(lang, "新規"), t.diff_addition)
    } else if file.old_path.is_some() {
        (tr(lang, "名前変更"), t.foreground_muted)
    } else {
        (tr(lang, "変更"), t.foreground_muted)
    };
    let chevron = if collapsed {
        &icons::CHEVRON_RIGHT
    } else {
        &icons::CHEVRON_DOWN
    };
    row()
        .key(format!("working-diff-header-{path}"))
        .role("button")
        .label(format!("{title} {status}"))
        .w_full()
        .h(38.)
        .px(12.)
        .gap(8.)
        .center_y()
        .fill(t.surface1)
        .border_sides([0., 0., 1., 0.], t.border)
        .hover_fill(t.surface_hover)
        .child(icon(chevron, 14.).color(t.foreground_muted))
        .child(
            text(title.clone())
                .font(type_scale::base())
                .color(t.foreground)
                .grow(1.)
                .min_w(0.)
                .truncate()
                .help(title),
        )
        .child(text(status).font(type_scale::sm()).color(color))
        .child(
            text(format!("+{}", file.additions))
                .font(type_scale::code())
                .color(t.diff_addition),
        )
        .child(
            text(format!("−{}", file.deletions))
                .font(type_scale::code())
                .color(t.diff_deletion),
        )
        .on_press(move |state: &mut State| state.toggle_diff_file(&path))
}

fn append_hunk(document: &mut El, hunk: &DiffHunk, t: &Theme) {
    let code = type_scale::code();
    let mut old = hunk.old_start as usize;
    let mut new = hunk.new_start as usize;
    let heading = hunk
        .lines
        .first()
        .filter(|line| line.r#type == DiffLineType::Header)
        .map(|line| line.content.clone())
        .unwrap_or_else(|| format!("@@ -{old},{} +{new},{} @@", hunk.old_count, hunk.new_count));
    document.push_child(
        text(heading)
            .font(code)
            .w_full()
            .px(12.)
            .py(3.)
            .fill(t.surface2)
            .color(t.foreground_muted)
            .truncate(),
    );
    for line in &hunk.lines {
        let (numbers, marker, color) = match line.r#type {
            DiffLineType::Header => continue,
            DiffLineType::Add => (format!("      {new:>5}"), "+", t.diff_addition),
            DiffLineType::Remove => (format!("{old:>5}      "), "-", t.diff_deletion),
            DiffLineType::Context => (format!("{old:>5} {new:>5}"), " ", t.foreground_muted),
        };
        old += usize::from(line.r#type != DiffLineType::Add);
        new += usize::from(line.r#type != DiffLineType::Remove);
        let mut item = row().w_full().px(8.).gap(8.);
        if line.r#type != DiffLineType::Context {
            item = item.fill(color.alpha(0.12));
        }
        document.push_child(
            item.child(
                text(numbers)
                    .w(code.size * 7.)
                    .font(code)
                    .color(t.foreground_muted),
            )
            .child(text(marker).w(code.size).font(code).color(color))
            .child(
                text(line.content.clone())
                    .font(code)
                    .grow(1.)
                    .min_w(0.)
                    .color(t.foreground)
                    .wrap(),
            ),
        );
    }
}
