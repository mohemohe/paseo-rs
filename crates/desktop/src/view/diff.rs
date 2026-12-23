//! Unified and split working-tree diff shared with the Changes list.
use crate::{
    State,
    explorer::{ChangesSurface, ExplorerTab, PendingDiscard},
    i18n::{Lang, tr},
    icons,
    preferences::DiffLayout,
    theme::{Theme, type_scale},
};
use paseo_protocol::ReviewCommentSide;
use paseo_protocol::checkout::{DiffFileStatus, DiffHunk, DiffLine, DiffLineType, ParsedDiffFile};
use rune::{El, ScrollSpec, Span, col, icon, row, spacer, text};
use rune_kit::{
    Kit,
    syntax::{Syntax, SyntaxTheme},
};

use super::ScrollBarExt;
use super::explorer::{comparison_menu, discard_dialog, error_row, other_comparison_link};
use super::icon_button;
use super::review::{FileReview, feedback};

pub(super) fn panel(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let layout = state.prefs.diff_layout();
    let label = match layout {
        DiffLayout::Unified => tr(lang, "左右比較差分に切り替え"),
        DiffLayout::Split => tr(lang, "ユニファイド差分に切り替え"),
    };
    let whitespace = if state.prefs.hides_whitespace() {
        tr(lang, "空白を表示")
    } else {
        tr(lang, "空白を非表示")
    };
    let button = |key: &'static str, label: &'static str| {
        row()
            .key(key)
            .role("button")
            .label(label)
            .px(8.)
            .py(4.)
            .hover_fill(t.surface_hover)
            .child(text(label).font(type_scale::sm()).color(t.foreground))
    };
    let toolbar = row()
        .w_full()
        .center_y()
        .px(8.)
        .py(4.)
        .border_sides([0., 0., 1., 0.], t.border)
        .child(comparison_menu(state, ChangesSurface::Diff, t, kit, layer))
        .child(spacer())
        .child(
            button("changes-toggle-whitespace", whitespace).on_press(State::toggle_diff_whitespace),
        )
        .child(
            button("changes-toggle-layout", label)
                .on_press(|state: &mut State| state.prefs.toggle_diff_layout()),
        );
    discard_dialog(state, ChangesSurface::Diff, t, kit, layer);
    // The explorer's own tabs show the error while they are open.
    let error = state
        .explorer_model()
        .and_then(|m| m.error.as_deref())
        .filter(|_| {
            !state.explorer_open
                || !matches!(
                    state.explorer_tab(),
                    ExplorerTab::Files | ExplorerTab::Changes
                )
        });
    col()
        .grow(1.)
        .shrink()
        .min_h(0.)
        .w_full()
        .child(toolbar)
        .children(error.map(|error| error_row(lang, error, t)))
        .child(document(state, layout, t, kit))
        .children(feedback(state, t, kit, layer))
}

fn document(state: &State, layout: DiffLayout, t: &Theme, kit: &Kit) -> El {
    document_body(state, layout, t, kit).with_scroll_bar(t)
}

fn document_body(state: &State, layout: DiffLayout, t: &Theme, kit: &Kit) -> El {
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
    if model.nothing_fits() {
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
        return document
            .child(message(tr(lang, "表示する変更はありません"), t))
            .children(other_comparison_link(state, ChangesSurface::Diff, t));
    }
    let palette = crate::theme::preview_syntax(t, &crate::theme::kit(t.dark));
    let discard = state.can_discard_changes();
    let comments = state.review_comments();
    let editor = state.review_editor();
    for file in files {
        let collapsed = model.collapsed_diffs.contains(&file.path);
        document.push_child(header(lang, file, collapsed, discard, t));
        if collapsed {
            continue;
        }
        match file.status {
            Some(DiffFileStatus::Binary) => {
                document.push_child(message(tr(lang, "バイナリファイル"), t));
            }
            Some(DiffFileStatus::TooLarge) => {
                document.push_child(message(tr(lang, "差分が大きすぎて表示できません"), t));
            }
            Some(DiffFileStatus::Ok) | None => {
                let review = FileReview {
                    lang,
                    path: &file.path,
                    comments,
                    editor,
                    t,
                    kit,
                };
                for hunk in &file.hunks {
                    append_hunk(&mut document, hunk, layout, &review, &palette);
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

fn header(lang: Lang, file: &ParsedDiffFile, collapsed: bool, discard: bool, t: &Theme) -> El {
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
    let discard = discard.then(|| {
        let pending = PendingDiscard {
            surface: ChangesSurface::Diff,
            path: path.clone(),
            old_path: file.old_path.clone(),
        };
        icon_button(
            format!("working-diff-discard-{path}"),
            &icons::TRASH_2,
            tr(lang, "変更を破棄"),
            24.,
            14.,
            t.foreground_muted,
            t,
        )
        .on_press(move |state: &mut State| state.request_discard(pending.clone()))
    });
    let open = (!file.is_deleted).then(|| {
        let target = path.clone();
        icon_button(
            format!("working-diff-open-{path}"),
            &icons::FILE,
            tr(lang, "ファイルを開く"),
            24.,
            14.,
            t.foreground_muted,
            t,
        )
        .on_press(move |state: &mut State| state.open_diff_file(&target))
    });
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
        .children(open)
        .children(discard)
        .on_press(move |state: &mut State| state.toggle_diff_file(&path))
}

fn append_hunk(
    document: &mut El,
    hunk: &DiffHunk,
    layout: DiffLayout,
    review: &FileReview<'_>,
    palette: &SyntaxTheme,
) {
    let t = review.t;
    let code = type_scale::code();
    let mut old = hunk.old_start as u64;
    let mut new = hunk.new_start as u64;
    document.push_child(
        text(crate::review::hunk_header(hunk))
            .font(code)
            .w_full()
            .px(12.)
            .py(3.)
            .fill(t.surface2)
            .color(t.foreground_muted)
            .truncate(),
    );
    if layout == DiffLayout::Split {
        for (left, right) in split_rows(&hunk.lines) {
            use ReviewCommentSide::{New, Old};
            let threads = [
                left.and_then(|_| review.thread(Old, old)),
                right.and_then(|_| review.thread(New, new)),
            ];
            document.push_child(
                row()
                    .w_full()
                    .child(split_cell(left, Old, &mut old, review, palette))
                    .child(
                        split_cell(right, New, &mut new, review, palette)
                            .border_sides([0., 0., 0., 1.], t.border),
                    ),
            );
            if threads.iter().any(Option::is_some) {
                document.push_child(row().w_full().items_start().children(
                    threads.map(|thread| thread.unwrap_or_else(col).w(0.).grow(1.).min_w(0.)),
                ));
            }
        }
        return;
    }
    for line in &hunk.lines {
        let numbers = match line.r#type {
            DiffLineType::Header => continue,
            DiffLineType::Add => format!("      {new:>5}"),
            DiffLineType::Remove => format!("{old:>5}      "),
            DiffLineType::Context => format!("{old:>5} {new:>5}"),
        };
        let (side, number) = match line.r#type {
            DiffLineType::Remove => (ReviewCommentSide::Old, old),
            _ => (ReviewCommentSide::New, new),
        };
        old += u64::from(line.r#type != DiffLineType::Add);
        new += u64::from(line.r#type != DiffLineType::Remove);
        let gutter = review.gutter(numbers, code.size * 7., side, number);
        document.push_child(line_cell(line, gutter, t, palette).w_full());
        if let Some(thread) = review.thread(side, number) {
            document.push_child(thread);
        }
    }
}

fn split_cell(
    line: Option<&DiffLine>,
    side: ReviewCommentSide,
    number: &mut u64,
    review: &FileReview<'_>,
    palette: &SyntaxTheme,
) -> El {
    let cell = match line {
        Some(line) => {
            let width = type_scale::code().size * 3.5;
            let gutter = review.gutter(format!("{number:>5}"), width, side, *number);
            *number += 1;
            line_cell(line, gutter, review.t, palette)
        }
        None => row().px(8.),
    };
    cell.w(0.).grow(1.).min_w(0.)
}

fn line_cell(line: &DiffLine, gutter: El, t: &Theme, palette: &SyntaxTheme) -> El {
    let code = type_scale::code();
    let (marker, color) = match line.r#type {
        DiffLineType::Add => ("+", t.diff_addition),
        DiffLineType::Remove => ("-", t.diff_deletion),
        _ => (" ", t.foreground_muted),
    };
    let mut item = row().px(8.).gap(8.).hover_group();
    if line.r#type != DiffLineType::Context {
        item = item.fill(color.alpha(0.12));
    }
    item.child(gutter)
        .child(text(marker).w(code.size).font(code).color(color))
        .child(
            text(line.content.clone())
                .font(code)
                .grow(1.)
                .min_w(0.)
                .color(t.foreground)
                .spans(line_spans(line, palette, t.dark))
                .wrap(),
        )
}

fn line_spans(line: &DiffLine, palette: &SyntaxTheme, dark: bool) -> Vec<Span> {
    let Some(tokens) = &line.tokens else {
        return Vec::new();
    };
    let (class, tag) =
        crate::theme::syntax_class_tag(crate::theme::appearance().syntax_theme, dark);
    let mut spans = Vec::new();
    let mut offset = 0;
    for token in tokens {
        let start = offset;
        offset += token.text.len();
        if line.content.get(start..offset) != Some(token.text.as_str()) {
            return Vec::new();
        }
        if start == offset {
            continue;
        }
        let color = match token.style.0.as_deref().unwrap_or_default() {
            "keyword" => palette.color(Syntax::Keyword),
            "type" => palette.color(Syntax::Type),
            "comment" | "meta" => palette.color(Syntax::Comment),
            "string" => palette.color(Syntax::String),
            "regexp" => palette.color(Syntax::Regex),
            "link" => palette.color(Syntax::Link),
            "function" | "definition" => palette.color(Syntax::Function),
            "number" | "literal" | "escape" => palette.color(Syntax::Number),
            "attribute" => palette.color(Syntax::Attribute),
            "property" => palette.color(Syntax::Property),
            "operator" => palette.color(Syntax::Operator),
            "variable" => palette.color(Syntax::Variable),
            "punctuation" => palette.color(Syntax::Punctuation),
            "heading" => palette.color(Syntax::Heading),
            "class" => class,
            "tag" => tag,
            _ => continue,
        };
        let mut span = Span::new(start, offset);
        span.color = Some(color);
        spans.push(span);
    }
    if offset != line.content.len() {
        spans.clear();
    }
    spans
}

type SplitRow<'a> = (Option<&'a DiffLine>, Option<&'a DiffLine>);

fn split_rows(lines: &[DiffLine]) -> Vec<SplitRow<'_>> {
    let mut rows = Vec::new();
    let (mut left, mut right) = (0, 0);
    for line in lines {
        match line.r#type {
            DiffLineType::Header => continue,
            DiffLineType::Context => {
                rows.push((Some(line), Some(line)));
                left = rows.len();
                right = rows.len();
            }
            DiffLineType::Remove | DiffLineType::Add => {
                // Each side fills its next available row until context realigns them.
                let removed = line.r#type == DiffLineType::Remove;
                let index = if removed { &mut left } else { &mut right };
                if *index == rows.len() {
                    rows.push((None, None));
                }
                if removed {
                    rows[*index].0 = Some(line);
                } else {
                    rows[*index].1 = Some(line);
                }
                *index += 1;
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use DiffLineType::*;

    #[test]
    fn spans_require_exact_utf8_content() {
        let palette = SyntaxTheme::neutral(false);
        let mut line = DiffLine {
            r#type: Add,
            content: "猫fn".into(),
            tokens: Some(vec![paseo_protocol::checkout::HighlightToken {
                text: "猫fn".into(),
                style: Some("keyword".into()).into(),
            }]),
        };
        assert_eq!(line_spans(&line, &palette, false).len(), 1);
        for mismatch in ["猫fn!", "猫if", "猫猫"] {
            line.content = mismatch.into();
            assert!(line_spans(&line, &palette, false).is_empty());
        }
    }

    fn pairs(types: &[DiffLineType]) -> Vec<(Option<usize>, Option<usize>)> {
        let lines: Vec<_> = types
            .iter()
            .enumerate()
            .map(|(i, &kind)| DiffLine {
                r#type: kind,
                content: i.to_string(),
                tokens: None,
            })
            .collect();
        let index = |line: &DiffLine| line.content.parse::<usize>().unwrap();
        split_rows(&lines)
            .into_iter()
            .map(|(l, r)| (l.map(index), r.map(index)))
            .collect()
    }

    #[test]
    fn only_removed() {
        assert_eq!(pairs(&[Remove, Remove]), [(Some(0), None), (Some(1), None)]);
    }

    #[test]
    fn only_added() {
        assert_eq!(pairs(&[Add, Add]), [(None, Some(0)), (None, Some(1))]);
    }

    #[test]
    fn context_appears_on_both_sides_without_header() {
        assert_eq!(pairs(&[Header, Context]), [(Some(1), Some(1))]);
    }

    #[test]
    fn unequal_runs_realign_at_context() {
        assert_eq!(
            pairs(&[Remove, Remove, Add, Context, Remove, Add, Add]),
            [
                (Some(0), Some(2)),
                (Some(1), None),
                (Some(3), Some(3)),
                (Some(4), Some(5)),
                (None, Some(6)),
            ]
        );
    }

    #[test]
    fn diff_tokens_follow_the_selected_syntax_palette() {
        use crate::preferences::{AppSettings, SyntaxThemeId};
        use crate::theme::{self, appearance, install_appearance};

        let original = appearance();
        let mut settings = AppSettings::default();
        settings.syntax_theme = SyntaxThemeId::One;
        install_appearance(theme::Appearance::from_settings(&settings));
        // (text, token style, light colour, dark colour) from the One palette.
        let tokens = [
            ("kw ", "keyword", "#a626a4", "#c678dd"),
            ("ty ", "type", "#c18401", "#e5c07b"),
            ("cm ", "comment", "#a0a1a7", "#5c6370"),
            ("mt ", "meta", "#a0a1a7", "#5c6370"),
            ("st ", "string", "#50a14f", "#98c379"),
            ("rx ", "regexp", "#50a14f", "#98c379"),
            ("ln ", "link", "#50a14f", "#98c379"),
            ("fn ", "function", "#4078f2", "#61afef"),
            ("df ", "definition", "#4078f2", "#61afef"),
            ("nm ", "number", "#986801", "#d19a66"),
            ("lt ", "literal", "#986801", "#d19a66"),
            ("es ", "escape", "#986801", "#d19a66"),
            ("at ", "attribute", "#986801", "#d19a66"),
            ("pr ", "property", "#986801", "#d19a66"),
            ("op ", "operator", "#0184bc", "#56b6c2"),
            ("vr ", "variable", "#383a42", "#abb2bf"),
            ("pn ", "punctuation", "#383a42", "#abb2bf"),
            ("hd ", "heading", "#4078f2", "#61afef"),
            ("cl ", "class", "#c18401", "#e5c07b"),
            ("tg ", "tag", "#e45649", "#e06c75"),
        ];
        for dark in [false, true] {
            let palette = theme::preview_syntax(theme::theme(dark), &theme::kit(dark));
            let line = DiffLine {
                r#type: Add,
                content: tokens.iter().map(|(text, ..)| *text).collect(),
                tokens: Some(
                    tokens
                        .iter()
                        .map(
                            |(text, style, ..)| paseo_protocol::checkout::HighlightToken {
                                text: (*text).into(),
                                style: Some((*style).into()).into(),
                            },
                        )
                        .collect(),
                ),
            };
            let spans = line_spans(&line, &palette, dark);
            assert_eq!(spans.len(), tokens.len(), "dark={dark}");
            for (span, (_, style, light, dark_color)) in spans.iter().zip(&tokens) {
                let hex = if dark { dark_color } else { light };
                assert_eq!(
                    span.color,
                    Some(rune::color::hex(hex).unwrap()),
                    "{style} should use {hex} (dark={dark})"
                );
            }
        }
        settings.syntax_theme = SyntaxThemeId::Github;
        install_appearance(theme::Appearance::from_settings(&settings));
        let github = [
            ("cl ", "class", "#953800", "#ffa657"),
            ("tg ", "tag", "#116329", "#7ee787"),
        ];
        for dark in [false, true] {
            let palette = theme::preview_syntax(theme::theme(dark), &theme::kit(dark));
            let line = DiffLine {
                r#type: Add,
                content: github.iter().map(|(text, ..)| *text).collect(),
                tokens: Some(
                    github
                        .iter()
                        .map(
                            |(text, style, ..)| paseo_protocol::checkout::HighlightToken {
                                text: (*text).into(),
                                style: Some((*style).into()).into(),
                            },
                        )
                        .collect(),
                ),
            };
            let spans = line_spans(&line, &palette, dark);
            assert_eq!(spans.len(), github.len(), "dark={dark}");
            for (span, (_, style, light, dark_color)) in spans.iter().zip(&github) {
                let hex = if dark { dark_color } else { light };
                assert_eq!(
                    span.color,
                    Some(rune::color::hex(hex).unwrap()),
                    "GitHub {style} should use {hex} (dark={dark})"
                );
            }
        }
        install_appearance(original);
    }
}
