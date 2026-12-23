//! Review comments inside the working diff, and the button that sends them to an agent.
use paseo_protocol::ReviewCommentSide;
use rune::{El, Key, KeyEvent, Tx, col, el, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem, Placement, TextArea};

use super::{action_button, icon_button};
use crate::State;
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::review::{Comment, Editor, Target};
use crate::theme::{Theme, type_scale};

const INPUT_KEY: &str = "review-editor-input";

/// What the diff needs to draw one file's comments.
pub(super) struct FileReview<'a> {
    pub(super) lang: Lang,
    pub(super) path: &'a str,
    pub(super) comments: &'a [Comment],
    pub(super) editor: Option<&'a Editor>,
    pub(super) t: &'a Theme,
    pub(super) kit: &'a Kit,
}

impl FileReview<'_> {
    fn comments_at(
        &self,
        side: ReviewCommentSide,
        line: u64,
    ) -> impl Iterator<Item = &Comment> + use<'_> {
        self.comments.iter().filter(move |comment| {
            comment.line_number == line && comment.side == side && comment.file_path == self.path
        })
    }

    /// Line numbers that start a comment when pressed.
    pub(super) fn gutter(
        &self,
        numbers: String,
        width: f32,
        side: ReviewCommentSide,
        line: u64,
    ) -> El {
        let t = self.t;
        let code = type_scale::code();
        let target = Target {
            file_path: self.path.to_owned(),
            side,
            line_number: line,
        };
        let mut gutter = el()
            .key(format!("review-add-{side:?}-{line}-{}", self.path))
            .role("button")
            .label(tr(self.lang, "レビューコメントを追加"))
            .w(width)
            .child(text(numbers).font(code).color(t.foreground_muted));
        if self.comments_at(side, line).next().is_some() {
            gutter = gutter.fill(t.surface2);
        }
        gutter
            .child(
                el().pin(None, Some(0.), Some(0.), None)
                    .size(code.line_height, code.line_height)
                    .center()
                    .radius(6.)
                    .fill(t.accent)
                    .child(icon(&icons::PLUS, 14.).color(t.accent_foreground))
                    .group_opacity(0., 1.),
            )
            .on_press_tx(move |state: &mut State, tx: &mut Tx| {
                state.start_review_comment(target.clone());
                tx.focus(INPUT_KEY, false);
            })
    }

    /// The comments on a line and the editor open there.
    pub(super) fn thread(&self, side: ReviewCommentSide, line: u64) -> Option<El> {
        let editor = self.editor.filter(|editor| {
            editor.target.line_number == line
                && editor.target.side == side
                && editor.target.file_path == self.path
        });
        let edited = editor.and_then(|editor| editor.comment_id.as_deref());
        let mut thread = col().w_full().px(12.).py(8.).gap(8.);
        let mut empty = true;
        let mut placed = false;
        for comment in self.comments_at(side, line) {
            empty = false;
            if let Some(editor) = editor.filter(|_| edited == Some(comment.id.as_str())) {
                placed = true;
                thread.push_child(self.editor(editor));
            } else {
                thread.push_child(self.comment(comment));
            }
        }
        if let Some(editor) = editor.filter(|_| !placed) {
            empty = false;
            thread.push_child(self.editor(editor));
        }
        (!empty).then_some(thread)
    }

    fn comment(&self, comment: &Comment) -> El {
        let t = self.t;
        let (edit, delete) = (comment.id.clone(), comment.id.clone());
        row()
            .key(format!("review-comment-{}", comment.id))
            .w_full()
            .px(12.)
            .py(8.)
            .gap(8.)
            .center_y()
            .radius(8.)
            .fill(t.surface2)
            .border(1., t.border_accent)
            .child(
                text(comment.body.clone())
                    .font(type_scale::base())
                    .color(t.foreground)
                    .grow(1.)
                    .min_w(0.)
                    .wrap(),
            )
            .child(
                icon_button(
                    format!("review-comment-edit-{}", comment.id),
                    &icons::PENCIL,
                    tr(self.lang, "レビューコメントを編集"),
                    26.,
                    14.,
                    t.foreground_muted,
                    t,
                )
                .on_press_tx(move |state: &mut State, tx: &mut Tx| {
                    state.edit_review_comment(&edit);
                    tx.focus(INPUT_KEY, false);
                }),
            )
            .child(
                icon_button(
                    format!("review-comment-delete-{}", comment.id),
                    &icons::TRASH_2,
                    tr(self.lang, "レビューコメントを削除"),
                    26.,
                    14.,
                    t.destructive,
                    t,
                )
                .on_press(move |state: &mut State| state.delete_review_comment(&delete)),
            )
    }

    fn editor(&self, editor: &Editor) -> El {
        let (lang, t) = (self.lang, self.t);
        let input = TextArea::new(&editor.input)
            .width(None)
            .auto_grow(2, 8)
            .return_inserts_newline(true)
            .label(tr(lang, "レビューコメント"))
            .placeholder(tr(lang, "コメントを入力"))
            .on_edit(State::review_input)
            .on_key_preview(|state: &mut State, event: &KeyEvent, _: &mut Tx| {
                let save = event.key == Key::Enter
                    && (event.mods.cmd || event.mods.ctrl)
                    && !event.mods.shift;
                if save {
                    state.save_review_comment();
                } else if event.key == Key::Escape {
                    state.cancel_review_comment();
                } else {
                    return false;
                }
                true
            })
            .build(self.kit)
            .key(INPUT_KEY)
            .w_full();
        col()
            .key("review-editor")
            .w_full()
            .padding(12.)
            .gap(12.)
            .radius(8.)
            .fill(t.surface2)
            .border(1., t.border_accent)
            .child(input)
            .child(
                row()
                    .w_full()
                    .justify_end()
                    .gap(8.)
                    .child(action_button(
                        "review-editor-cancel",
                        tr(lang, "キャンセル"),
                        tr(lang, "レビューコメントをキャンセル"),
                        true,
                        t.surface2,
                        t.foreground,
                        |state, _| state.cancel_review_comment(),
                    ))
                    .child(action_button(
                        "review-editor-save",
                        tr(lang, "コメント"),
                        tr(lang, "レビューコメントを保存"),
                        !editor.input.text.trim().is_empty(),
                        t.accent,
                        t.accent_foreground,
                        |state, _| state.save_review_comment(),
                    )),
            )
    }
}

/// Upstream `ReviewFeedbackAction`: shown while the diff has comments.
pub(super) fn feedback(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let lang = state.settings.lang();
    let feedback = state.review_feedback()?;
    let label = trf(
        lang,
        if feedback.sending {
            "フィードバックを送信中 ({0})"
        } else {
            "フィードバックを送信 ({0})"
        },
        &[&feedback.count.to_string()],
    );
    let mut menu = Menu::new("review-feedback-menu")
        .label(tr(lang, "エージェントを選択"))
        .trigger(action_button(
            "review-feedback",
            label.clone(),
            label,
            feedback.can_send,
            t.accent,
            t.accent_foreground,
            |state, _| state.press_review_feedback(),
        ))
        .placement(Placement::Top)
        .open(state.reviews.choosing && feedback.can_send);
    for (agent_id, title) in feedback.recipients {
        menu = menu.item(
            MenuItem::new(title)
                .key(format!("review-feedback-{agent_id}"))
                .on_select(move |state: &mut State| state.send_review_feedback(&agent_id)),
        );
    }
    let action = menu
        .on_close(|state: &mut State| state.reviews.choosing = false)
        .build(kit, layer);
    Some(
        col()
            .w_full()
            .px(16.)
            .py(8.)
            .gap(8.)
            .items_center()
            .border_sides([1., 0., 0., 0.], t.border)
            .children(feedback.notice.map(|notice| {
                text(tr(lang, notice))
                    .role("alert")
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .wrap()
            }))
            .child(action),
    )
}
