//! The search widget a pane draws over its content (upstream `PaneFind`). What is searched supplies
//! the state and the commands.

use rune::{Color, El, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::TextInput;

use crate::i18n::{Lang, tr};
use crate::theme::{self, Theme, metrics, type_scale};
use crate::{State, icons};

const FIELD_HEIGHT: f32 = 28.;
const PADDING: f32 = 6.;
const GAP: f32 = 4.;
const BUTTON: f32 = 20.;
pub(crate) const WIDTH: f32 = 340.;

pub(super) struct PaneFind<'a> {
    /// What the keys of the parts start with.
    pub key: &'static str,
    pub placeholder: &'static str,
    pub input: &'a TextEdit,
    pub edit: fn(&mut State) -> &mut TextEdit,
    pub changed: fn(&mut State, &mut Tx),
    pub status: String,
    pub can_navigate: bool,
    /// Goes to the match before when `true`, and to the next one otherwise.
    pub step: fn(&mut State, bool, &mut Tx),
    pub close: fn(&mut State, &mut Tx),
    pub replace: Option<Replace<'a>>,
}

pub(super) struct Replace<'a> {
    pub expanded: bool,
    pub toggle: fn(&mut State, &mut Tx),
    pub input: &'a TextEdit,
    pub edit: fn(&mut State) -> &mut TextEdit,
    /// Replaces every match when `true`.
    pub run: fn(&mut State, bool, &mut Tx),
}

/// How tall the widget is, with the row that replaces or without.
pub(crate) fn height(replaces: bool) -> f32 {
    let rows = FIELD_HEIGHT * if replaces { 2. } else { 1. };
    rows + if replaces { GAP } else { 0. } + 2. * (PADDING + 1.)
}

fn field(input: &TextEdit, field: El, t: &Theme) -> El {
    let field = field
        .grow(1.)
        .shrink()
        .min_w(0.)
        .radius(6.)
        .fill(t.surface2);
    if input.focused {
        field.border(1., t.border_focus).outline(2., 1., t.accent)
    } else {
        field
            .border(1., Color::TRANSPARENT)
            .hover_border(t.border_accent)
    }
}

fn button(key: String, label: &str, glyph: El, enabled: bool, t: &Theme) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .help(label)
        .help_delay(0.3)
        .focusable(enabled)
        .disabled(!enabled)
        .opacity(if enabled { 1. } else { 0.5 })
        .size(BUTTON, BUTTON)
        .radius(6.)
        .center()
        .hover_fill(t.interaction_highlight)
        .child(glyph.color(t.foreground_muted))
}

fn action(key: String, label: &str, enabled: bool, t: &Theme) -> El {
    let caption = text(label).font(type_scale::sm()).color(t.foreground);
    el().key(key)
        .role("button")
        .label(label)
        .focusable(enabled)
        .disabled(!enabled)
        .opacity(if enabled { 1. } else { 0.5 })
        .center()
        .h(FIELD_HEIGHT)
        .px(8.)
        .radius(6.)
        .hover_fill(t.interaction_highlight)
        .child(caption)
}

impl PaneFind<'_> {
    /// The widget, for the pane to pin. More may follow the controls in it.
    pub fn build(self, lang: Lang, t: &Theme) -> El {
        let key = |part: &str| format!("{}-{part}", self.key);
        let input = |edit, label: &'static str| {
            TextInput::new(edit)
                .placeholder(label)
                .label(label)
                .plain()
                .text_style(type_scale::sm())
                .height(FIELD_HEIGHT)
                .width(None)
        };
        let status = text(self.status)
            .key(key("status"))
            .role("status")
            .label(tr(lang, "検索結果"))
            .font(type_scale::sm())
            .color(t.foreground_muted);
        let query = input(self.input, self.placeholder)
            .autofocus()
            .on_edit(self.edit)
            .on_change(self.changed)
            .trailing(status)
            .build(&theme::kit(t.dark))
            .key(key("input"));
        let (step, close) = (self.step, self.close);
        let glyph = |icon_of| icon(icon_of, metrics::ICON_SM);
        let up = glyph(&icons::ARROW_UP);
        let down = glyph(&icons::ARROW_UP).rotate(std::f32::consts::PI);
        let enabled = self.can_navigate;
        let line = || row().w_full().items_center().gap(GAP);
        let mut rows = col().grow(1.).shrink().min_w(0.).gap(GAP).child(
            line()
                .child(field(self.input, query, t))
                .child(
                    button(key("previous"), tr(lang, "前の一致"), up, enabled, t)
                        .on_press_tx(move |state: &mut State, tx| step(state, true, tx)),
                )
                .child(
                    button(key("next"), tr(lang, "次の一致"), down, enabled, t)
                        .on_press_tx(move |state: &mut State, tx| step(state, false, tx)),
                )
                .child(
                    button(
                        key("close"),
                        tr(lang, "検索を閉じる"),
                        glyph(&icons::X),
                        true,
                        t,
                    )
                    .on_press_tx(close),
                ),
        );
        let (blur, alpha) = if t.dark { (8., 0.20) } else { (16., 0.04) };
        let mut controls = row()
            .w_full()
            .padding(PADDING)
            .gap(GAP)
            .fill(t.surface1)
            .border(1., t.border_accent)
            .border_layout()
            .radius(8.)
            .shadow(4., blur, Color::BLACK.alpha(alpha));
        if let Some(replace) = &self.replace {
            let chevron = if replace.expanded {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            };
            let label = tr(lang, "置換を切り替え");
            controls.push_child(
                col().h(FIELD_HEIGHT).center().child(
                    button(key("toggle-replace"), label, glyph(chevron), true, t)
                        .expanded(replace.expanded)
                        .on_press_tx(replace.toggle),
                ),
            );
            if replace.expanded {
                let with = input(replace.input, tr(lang, "置換後の文字列"))
                    .on_edit(replace.edit)
                    .build(&theme::kit(t.dark))
                    .key(key("replacement"));
                let run = replace.run;
                rows.push_child(
                    line()
                        .child(field(replace.input, with, t))
                        .child(
                            action(key("replace"), tr(lang, "置換"), enabled, t)
                                .on_press_tx(move |state: &mut State, tx| run(state, false, tx)),
                        )
                        .child(
                            action(key("replace-all"), tr(lang, "すべて置換"), enabled, t)
                                .on_press_tx(move |state: &mut State, tx| run(state, true, tx)),
                        ),
                );
            }
        }
        col()
            .key(self.key)
            .role("search")
            .label(tr(lang, "検索"))
            .w_full()
            .max_w(WIDTH)
            .child(controls.child(rows))
    }
}
