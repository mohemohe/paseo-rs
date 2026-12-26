use super::{card, page, section, setting_row};
use crate::i18n::{Lang, tr, trf};
use crate::preferences::{AppSettings, ContentWidth, SyntaxThemeId, sanitize_font_family};
use crate::state::{AppearanceDrafts, State, update_settings};
use crate::theme::{self, Theme, type_scale};
use rune::{Color, El, Tx, col, el, icon, row, text};
use rune_kit::{
    CodecDraft, Int64Codec, Kit, Markdown, Menu, MenuItem, NumberField, NumberFieldCodec,
    NumberFieldState, TextInput, syntax,
};

fn segments<T: Copy + Eq + 'static>(
    key: &'static str,
    label: &'static str,
    current: T,
    options: [(T, &'static str, &'static str); 3],
    select: fn(&mut State, T),
    t: &Theme,
) -> El {
    row()
        .key(key)
        .role("radiogroup")
        .label(label)
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .children(options.into_iter().map(|(preference, slug, title)| {
            let selected = preference == current;
            el().key(format!("{key}-{slug}"))
                .role("radio")
                .label(format!("{label}: {title}"))
                .checked(selected)
                .focusable(true)
                .min_h(28.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .fill(if selected {
                    t.surface3
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    t.surface3
                } else {
                    t.surface_hover
                })
                .child(
                    text(title)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.foreground
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| select(state, preference))
        }))
}

pub(super) fn appearance_page(
    state: &State,
    t: &Theme,
    compact: bool,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let themes = super::super::theme_picker::theme_picker(state, "settings-theme", compact, t);
    let widths = segments(
        "settings-content-width",
        tr(lang, "コンテンツ幅"),
        state.settings.content_width,
        [
            (ContentWidth::Default, "default", tr(lang, "標準")),
            (ContentWidth::Wide, "wide", tr(lang, "ワイド")),
            (ContentWidth::Full, "full", tr(lang, "全幅")),
        ],
        |state, width| update_settings(state, |s| s.content_width = width),
        t,
    );
    let group = |slug: &str, title: &str, rows| {
        section(format!("settings-{slug}-section"), title, t).child(card(
            format!("settings-{slug}-card"),
            rows,
            t,
        ))
    };
    page("settings-appearance", tr(lang, "外観"), None, t)
        .child(group(
            "theme",
            tr(lang, "テーマ"),
            vec![el().w_full().padding(8.0).child(themes)],
        ))
        .child(group(
            "fonts",
            tr(lang, "フォント"),
            font_rows(lang, &state.appearance_drafts, t, kit),
        ))
        .child(group(
            "layout",
            tr(lang, "レイアウト"),
            vec![setting_row(
                tr(lang, "コンテンツ幅"),
                Some(tr(lang, "チャット、入力欄、Markdown プレビューの幅").into()),
                Some(widths),
                t,
            )],
        ))
        .child(group(
            "syntax",
            tr(lang, "構文ハイライト"),
            vec![setting_row(
                tr(lang, "ハイライトテーマ"),
                Some(tr(lang, "コード用の色、アプリのテーマとは独立しています").into()),
                Some(syntax_menu(state, t, kit, layer)),
                t,
            )],
        ))
        .child(group(
            "preview",
            tr(lang, "プレビュー"),
            vec![preview(lang, t, kit)],
        ))
}

/// Keep Rune's last accepted value at the saved size until Enter or blur.
/// Otherwise clearing a valid draft reverts to the last number typed.
struct FontSizeCodec(Int64Codec);

impl NumberFieldCodec for FontSizeCodec {
    fn parse_draft(&self, text: &str) -> CodecDraft {
        match self.0.parse_draft(text) {
            CodecDraft::Valid(_) => CodecDraft::Intermediate,
            draft => draft,
        }
    }

    fn commit(&self, text: &str, previous: Option<&str>) -> Option<String> {
        self.0.commit(text, previous)
    }

    fn allow_empty(&self) -> bool {
        false
    }

    fn step(&self, current: Option<&str>, steps: i64) -> Option<String> {
        NumberFieldCodec::step(&self.0, current, steps)
    }

    fn at_min(&self, current: Option<&str>) -> bool {
        self.0.at_min(current)
    }

    fn at_max(&self, current: Option<&str>) -> bool {
        self.0.at_max(current)
    }

    fn to_f64(&self, text: &str) -> Option<f64> {
        self.0.to_f64(text)
    }

    fn range_f64(&self) -> Option<(f64, f64)> {
        self.0.range_f64()
    }

    fn step_f64(&self) -> Option<f64> {
        self.0.step_f64()
    }

    fn from_f64(&self, value: f64) -> Option<String> {
        self.0.from_f64(value)
    }
}

fn font_rows(lang: Lang, d: &AppearanceDrafts, t: &Theme, kit: &Kit) -> Vec<El> {
    let size = |key: &'static str,
                label: &'static str,
                hint: &str,
                range,
                draft: &NumberFieldState,
                edit: fn(&mut AppearanceDrafts) -> &mut NumberFieldState,
                setting: fn(&mut AppSettings) -> &mut f32| {
        let field = NumberField::new(draft)
            .label(label)
            .codec(FontSizeCodec(
                Int64Codec::new().range(range).allow_empty(false),
            ))
            .width(Some(96.0))
            .on_edit(move |s: &mut State| edit(&mut s.appearance_drafts))
            .on_commit(move |s: &mut State, value| {
                if let Some(value) = value
                    && *setting(&mut s.settings) != value as f32
                {
                    update_settings(s, |settings| *setting(settings) = value as f32);
                }
            })
            .build(kit)
            .key(key);
        setting_row(label, Some(hint.into()), Some(field), t)
    };
    let family = TextInput::new(&d.family)
        .label(tr(lang, "コードフォントファミリー"))
        .placeholder(tr(lang, "システムデフォルト"))
        .width(Some(210.0))
        .text_style(type_scale::base())
        .on_edit(|s: &mut State| &mut s.appearance_drafts.family)
        .on_submit(|s: &mut State, tx| {
            commit_family(s, tx);
            tx.blur();
        })
        .on_blur(commit_family)
        .build(kit)
        .key("settings-code-font");
    let ui = size(
        "settings-ui-size",
        tr(lang, "インターフェースサイズ"),
        tr(lang, "ナビゲーション、コントロール、ラベルに使用されます"),
        10..=21,
        &d.ui,
        |d| &mut d.ui,
        |s| &mut s.ui_base_font_size,
    );
    let content = size(
        "settings-content-size",
        tr(lang, "コンテンツサイズ"),
        tr(
            lang,
            "チャットテキストとレンダリングされた Markdown に使用されます",
        ),
        10..=21,
        &d.content,
        |d| &mut d.content,
        |s| &mut s.content_font_size,
    );
    let family = setting_row(
        tr(lang, "コードフォント"),
        Some(tr(lang, "コード、差分、ターミナル出力で使用されます。システムデフォルトにするには空のままにしてください").into()),
        Some(family),
        t,
    );
    let code = size(
        "settings-code-size",
        tr(lang, "コードサイズ"),
        tr(lang, "コード、差分、ターミナル出力に使用されます"),
        9..=22,
        &d.code,
        |d| &mut d.code,
        |s| &mut s.code_font_size,
    );
    vec![ui, content, family, code]
}

fn commit_family(state: &mut State, tx: &mut Tx) {
    let raw = &state.appearance_drafts.family.text;
    if let Some(family) = sanitize_font_family(raw)
        && family != state.settings.mono_font_family
    {
        update_settings(state, |s| s.mono_font_family = family);
        super::super::apply_fonts(state, tx);
    }
    state
        .appearance_drafts
        .family
        .replace_text(&state.settings.mono_font_family);
}

fn syntax_menu(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let current = state.settings.syntax_theme;
    let open = state.appearance_drafts.syntax_open;
    let trigger = row()
        .key("settings-syntax-trigger")
        .role("button")
        .focusable(true)
        .label(trf(lang, "ハイライトテーマ: {0}", &[current.label()]))
        .center_y()
        .gap(12.0)
        .px(12.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .child(
            text(current.label())
                .font(type_scale::base())
                .color(t.foreground),
        )
        .child(icon(&crate::icons::CHEVRON_DOWN, 16.0).color(t.foreground_muted))
        .on_press(move |s: &mut State| s.appearance_drafts.syntax_open = !open);
    let mut menu = Menu::new("settings-syntax-menu")
        .label(tr(lang, "ハイライトテーマ"))
        .trigger(trigger)
        .open(open)
        .min_width(160.0);
    for id in SyntaxThemeId::ALL {
        menu = menu.item(
            MenuItem::new(id.label())
                .key(format!("settings-syntax-{id:?}"))
                .checked(current == id)
                .on_select(move |s: &mut State| {
                    s.appearance_drafts.syntax_open = false;
                    update_settings(s, |settings| settings.syntax_theme = id);
                }),
        );
    }
    menu.on_close(|s: &mut State| s.appearance_drafts.syntax_open = false)
        .build(kit, layer)
}

fn preview(lang: Lang, t: &Theme, kit: &Kit) -> El {
    let (code_bg, code_fg) = theme::code_colors(t, t.surface0);
    let palette = theme::preview_syntax(t, kit);
    let lines = [
        "  // Format a price for display",
        "- export function formatPrice(cents: number) {",
        "+ export function formatPrice(cents: number): string {",
        "    const amount = cents / 100;",
        r#"-   return "$" + amount;"#,
        "+   return `$${amount.toFixed(2)}`;",
        "  }",
    ];
    let diff = col()
        .w_full()
        .fill(code_bg)
        .py(8.0)
        .radius(6.0)
        .children(lines.into_iter().map(|line| {
            let fill = match line.as_bytes()[0] {
                b'-' => rune::color::hex("#f85149").unwrap().alpha(0.1),
                b'+' => rune::color::hex("#2ea043").unwrap().alpha(0.15),
                _ => Color::TRANSPARENT,
            };
            let highlights = syntax::highlight(Some("typescript"), &line[2..]);
            text(line)
                .font(type_scale::code())
                .color(code_fg)
                .spans(palette.spans(&highlights, 2))
                .w_full()
                .wrap()
                .px(8.0)
                .fill(fill)
        }));
    col()
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .child(
            text(tr(lang, "コンテンツとコードのプレビュー"))
                .font(type_scale::base())
                .color(t.foreground),
        )
        .child(
            Markdown::new(tr(
                lang,
                "**価格の表示**を更新しました。金額は小数点以下 2 桁で表示されます。",
            ))
            .render(&theme::markdown_style(t, kit)),
        )
        .child(diff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Key, KeyEvent, Runtime};

    fn type_text(rt: &mut Runtime<State>, value: &str) {
        for ch in value.chars() {
            rt.key(KeyEvent::from(Key::Text(ch.to_string())));
            rt.frame(1.0 / 60.0);
        }
    }

    fn appearance() -> Runtime<State> {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280., 1400.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        assert_eq!(rt.font_families(), (crate::SANS_FAMILIES, "ui-monospace"));
        rt.click("sidebar-settings");
        rt.click("settings-nav-appearance");
        rt
    }

    #[test]
    fn settings_width_and_syntax() {
        let mut rt = appearance();
        rt.click("settings-content-width-wide");
        assert_eq!(rt.state.settings.content_width, ContentWidth::Wide);
        rt.click("settings-syntax-trigger");
        rt.click("settings-syntax-Dracula");
        assert_eq!(rt.state.settings.syntax_theme, SyntaxThemeId::Dracula);
    }

    #[test]
    fn settings_size_commit() {
        let mut rt = appearance();
        rt.click("settings-content-size");
        rt.update(|s, _| s.appearance_drafts.content.edit_mut().set_selection(0, 2));
        type_text(&mut rt, "18");
        assert_eq!(rt.state.appearance_drafts.content.text(), "18");
        assert_ne!(rt.state.settings.content_font_size, 18.);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.content_font_size, 18.);
    }

    #[test]
    fn settings_size_cleared_after_typing_restores_saved_value() {
        let mut rt = appearance();
        assert_eq!(rt.state.settings.content_font_size, 15.);
        rt.click("settings-content-size");
        rt.update(|s, _| s.appearance_drafts.content.edit_mut().set_selection(0, 2));
        type_text(&mut rt, "18");
        assert_eq!(rt.state.appearance_drafts.content.text(), "18");
        rt.update(|s, _| s.appearance_drafts.content.edit_mut().set_selection(0, 2));
        rt.key(KeyEvent::from(Key::Backspace));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance_drafts.content.text(), "");
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.content_font_size, 15.);
        assert_eq!(rt.state.appearance_drafts.content.text(), "15");
    }

    #[test]
    fn settings_size_clamps_on_blur_and_reverts_empty() {
        let mut rt = appearance();
        rt.click("settings-content-size");
        rt.update(|s, _| s.appearance_drafts.content.edit_mut().set_selection(0, 2));
        type_text(&mut rt, "99");
        rt.click("settings-code-font");
        assert_eq!(rt.state.settings.content_font_size, 21.);
        rt.click("settings-content-size");
        rt.update(|s, _| s.appearance_drafts.content.edit_mut().set_selection(0, 2));
        rt.key(KeyEvent::from(Key::Backspace));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance_drafts.content.text(), "21");
        assert_eq!(rt.state.settings.content_font_size, 21.);
    }

    #[test]
    fn settings_font_on_mount() {
        let mut state = State::default();
        state.settings.mono_font_family = "Menlo".into();
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        assert_eq!(
            rt.font_families(),
            (crate::SANS_FAMILIES, "Menlo, ui-monospace")
        );
    }

    #[test]
    fn fonts_follow_a_change_made_without_tx() {
        let mut rt = appearance();
        rt.poll = Some(|state, _, tx| crate::view::poll_fonts(state, tx));
        rt.state.settings.mono_font_family = "Menlo".into();
        rt.frame(1.0 / 60.0);
        rt.frame(2.0 / 60.0);
        assert_eq!(
            rt.font_families(),
            (crate::SANS_FAMILIES, "Menlo, ui-monospace")
        );
    }

    #[test]
    fn only_japanese_text_on_windows_names_the_japanese_ui_font() {
        for tag in ["ja", "ja-JP"] {
            assert_eq!(crate::sans_families(true, Some(tag)), "Inter, Yu Gothic UI");
            assert_eq!(crate::sans_families(false, Some(tag)), crate::SANS_FAMILIES);
        }
        for tag in [None, Some("zh-Hans-CN"), Some("ko-KR")] {
            assert_eq!(crate::sans_families(true, tag), crate::SANS_FAMILIES);
        }
    }

    #[test]
    fn settings_font_rejects_invalid() {
        let mut rt = appearance();
        rt.click("settings-code-font");
        type_text(&mut rt, "Menlo");
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.settings.mono_font_family, "Menlo");
        assert_eq!(
            rt.font_families(),
            (crate::SANS_FAMILIES, "Menlo, ui-monospace")
        );
        for invalid in [";", "'", "\"", "\\"] {
            rt.click("settings-code-font");
            type_text(&mut rt, invalid);
            assert!(rt.state.appearance_drafts.family.text.contains(invalid));
            rt.click("settings-ui-size");
            assert_eq!(rt.state.settings.mono_font_family, "Menlo");
            assert_eq!(rt.state.appearance_drafts.family.text, "Menlo");
        }
        rt.click("settings-code-font");
        rt.update(|s, _| s.appearance_drafts.family.replace_text("   "));
        rt.click("settings-ui-size");
        assert_eq!(rt.state.settings.mono_font_family, "");
        assert_eq!(rt.state.appearance_drafts.family.text, "");
        assert_eq!(rt.font_families(), (crate::SANS_FAMILIES, "ui-monospace"));
    }
}
