//! The themes as tiles, each with a small preview in its own colors (upstream `ThemePicker`).
//! Settings and the first-run setup share it.

use rune::{Color, El, col, el, row, text};

use crate::i18n::tr;
use crate::plugin_themes;
use crate::state::{State, ThemePreference, set_theme_preference};
use crate::theme::{Theme, built_in, type_scale};
use crate::theme_variants::{self, VARIANTS};

const GAP: f32 = 8.0;

pub(super) fn theme_picker(state: &State, key: &'static str, compact: bool, t: &Theme) -> El {
    let lang = state.settings.lang();
    let built_in_themes = [
        (ThemePreference::System, "system", "システム"),
        (ThemePreference::Light, "light", "ライト"),
        (ThemePreference::Dark, "dark", "ダーク"),
    ]
    .into_iter()
    .chain(VARIANTS.iter().map(|variant| {
        let choice = ThemePreference::Variant(variant.setting);
        (choice, variant.setting.as_str(), variant.label)
    }))
    .map(|(choice, slug, label)| {
        let preview = match choice {
            ThemePreference::System => system_preview(),
            ThemePreference::Variant(variant) => {
                let palette = theme_variants::palette(variant);
                let t = palette.as_deref().unwrap_or(built_in(true));
                frame().child(preview(t))
            }
            choice => frame().child(preview(built_in(choice.is_dark(true)))),
        };
        let selected = state.theme_preference == choice;
        tile(
            format!("{key}-{slug}"),
            tr(lang, label),
            selected,
            preview,
            t,
        )
        .on_press(move |state: &mut State| set_theme_preference(state, choice))
    });
    let current = plugin_themes::selected(state);
    let plugin_themes = plugin_themes::options(state).into_iter().map(|theme| {
        let palette = plugin_themes::palette(&theme.contribution);
        tile(
            format!("{key}-{}", theme.id),
            &theme.contribution.name,
            current == Some(theme.id.as_str()),
            frame().child(preview(&palette)),
            t,
        )
        .on_press(move |state: &mut State| plugin_themes::select(state, &theme.id))
    });
    let tiles = built_in_themes.chain(plugin_themes).map(|tile| {
        el().w_frac(if compact { 1.0 / 3.0 } else { 0.2 })
            .padding(GAP / 2.0)
            .child(tile)
    });
    row()
        .key(key)
        .role("radiogroup")
        .label(tr(lang, "テーマ"))
        .w_full()
        .flex_wrap()
        .items_start()
        .children(tiles)
}

fn tile(key: String, label: &str, selected: bool, preview: El, t: &Theme) -> El {
    col()
        .key(key)
        .role("radio")
        .label(label.to_owned())
        .checked(selected)
        .focusable(true)
        .w_full()
        .padding(4.0)
        .gap(4.0)
        .radius(8.0)
        .border(
            2.0,
            if selected {
                t.accent
            } else {
                Color::TRANSPARENT
            },
        )
        .hover_fill(if selected {
            Color::TRANSPARENT
        } else {
            t.surface2
        })
        .child(preview.border(1.0, t.border))
        .child(
            text(label.to_owned())
                .font(type_scale::sm())
                .color(t.foreground)
                .w_full()
                .px(4.0)
                .wrap()
                .max_lines(2),
        )
}

fn frame() -> El {
    row().w_full().aspect_ratio(16.0 / 9.0).clip_rounded(6.0)
}

/// A sketch of the app: the sidebar, some text and an accent bubble.
fn preview(t: &Theme) -> El {
    let line = |width: f32| {
        el().w_frac(width)
            .h(3.0)
            .radius(1.5)
            .fill(t.foreground_muted.alpha(0.6))
    };
    row()
        .w_full()
        .h_full()
        .fill(t.surface0)
        .child(
            col()
                .w(24.0)
                .h_full()
                .px(4.0)
                .py(5.0)
                .gap(3.0)
                .fill(t.surface_sidebar)
                .children([1.0, 0.6, 0.8].map(line)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .padding(5.0)
                .gap(3.0)
                .child(el().w_frac(0.55).h(4.0).radius(2.0).fill(t.foreground))
                .children([0.9, 0.65].map(line))
                .child(el().grow(1.0))
                .child(
                    el().self_end()
                        .w_frac(0.45)
                        .h(7.0)
                        .radius(3.5)
                        .fill(t.accent),
                ),
        )
}

/// Light on the left half and dark on the right.
fn system_preview() -> El {
    let half = |dark| {
        let whole = el().w_frac(2.0).h_full().child(preview(built_in(dark)));
        let half = row().w_frac(0.5).h_full().clip_rounded(0.0);
        if dark {
            half.justify_end().child(whole)
        } else {
            half.child(whole)
        }
    };
    frame().child(half(false)).child(half(true))
}
